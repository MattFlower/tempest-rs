"""A stand-in language server for the tests: speaks the wire format and
does a few scripted things."""
import json
import sys

import os
import re
import urllib.parse

cancelled = []
documents = {}
versions = {}
opened = {}
watched = []


def path_of(uri):
    return urllib.parse.unquote(uri[len("file://"):])


def word_at(text, line, character):
    """The word at a place, and where it starts and ends in its line."""
    lines = text.split("\n")
    if line >= len(lines):
        return None
    for found in re.finditer(r"\w+", lines[line]):
        if found.start() <= character <= found.end():
            return found.group(0), found.start(), found.end()
    return None


def span(line, start, end):
    return {"start": {"line": line, "character": start}, "end": {"line": line, "character": end}}


def occurrences(word, uri, with_files):
    """Every place the word is: in the open documents and, if asked, in the
    other files of the document's folder, as they are on disk."""
    texts = dict(documents)
    if with_files:
        folder = os.path.dirname(path_of(uri))
        for name in sorted(os.listdir(folder)):
            other = "file://" + urllib.parse.quote(os.path.join(folder, name))
            if other not in texts and name.endswith(os.path.splitext(uri)[1]):
                with open(os.path.join(folder, name)) as file:
                    texts[other] = file.read()
    found = []
    for where in sorted(texts):
        for number, line in enumerate(texts[where].split("\n")):
            for match in re.finditer(r"\b%s\b" % re.escape(word), line):
                found.append((where, span(number, match.start(), match.end())))
    return found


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
            "capabilities": {
                "hoverProvider": True, "documentFormattingProvider": True,
                "documentRangeFormattingProvider": True,
                "documentOnTypeFormattingProvider": {
                    "firstTriggerCharacter": ";",
                    "moreTriggerCharacter": ["\n"]},
                "referencesProvider": True, "documentSymbolProvider": True,
                "renameProvider": {"prepareProvider": True},
                "signatureHelpProvider": {"triggerCharacters": ["(", ","]}},
            "root": params["rootUri"], "folder": params["workspaceFolders"][0]["name"]}})
    elif method == "initialized":
        send({"jsonrpc": "2.0", "method": "window/logMessage", "params": {"type": 3, "message": "ready to go"}})
        # Ask the client something, as real servers do; it must answer.
        send({"jsonrpc": "2.0", "id": "cfg", "method": "workspace/configuration",
              "params": {"items": [{"section": "a"}, {"section": "b"}]}})
        if "--watch" in sys.argv:
            # Asks to hear only of its own kind of file.
            send({"jsonrpc": "2.0", "id": "reg", "method": "client/registerCapability",
                  "params": {"registrations": [{"id": "w", "method": "workspace/didChangeWatchedFiles",
                             "registerOptions": {"watchers": [{"globPattern": "**/*.watch"}]}}]}})
    elif method is None and ident == "reg":
        send({"jsonrpc": "2.0", "method": "window/logMessage",
              "params": {"type": 3, "message": "registered"}})
    elif method == "workspace/didChangeWatchedFiles":
        watched.extend(params["changes"])
    elif method == "test/watched":
        send({"jsonrpc": "2.0", "id": ident, "result": watched})
    elif method is None and ident == "cfg":
        send({"jsonrpc": "2.0", "method": "window/logMessage",
              "params": {"type": 3, "message": "configuration: " + json.dumps(message.get("result"))}})
    elif method == "textDocument/didOpen":
        documents[params["textDocument"]["uri"]] = params["textDocument"]["text"]
        versions[params["textDocument"]["uri"]] = params["textDocument"].get("version", 0)
        opened[params["textDocument"]["uri"]] = opened.get(params["textDocument"]["uri"], 0) + 1
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {
            "uri": params["textDocument"]["uri"],
            "diagnostics": [{"message": "seen " + params["textDocument"]["text"]}]}})
    elif method == "textDocument/didChange":
        documents[params["textDocument"]["uri"]] = params["contentChanges"][0]["text"]
        versions[params["textDocument"]["uri"]] = params["textDocument"]["version"]
    elif method == "textDocument/didClose":
        documents.pop(params["textDocument"]["uri"], None)
        versions.pop(params["textDocument"]["uri"], None)
    elif method == "test/document":
        # What it holds of a document: null if it is not open.
        uri = params["uri"]
        send({"jsonrpc": "2.0", "id": ident, "result": None if uri not in documents else {
            "text": documents[uri], "version": versions[uri], "opened": opened.get(uri, 0)}})
    elif method == "textDocument/formatting":
        # "Formats" by upper-casing the first line of what it was last sent.
        text = documents.get(params["textDocument"]["uri"], "")
        first = text.split("\n")[0]
        send({"jsonrpc": "2.0", "id": ident, "result": [{
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": len(first)}},
            "newText": first.upper()}]})
    elif method == "textDocument/rangeFormatting":
        # "Formats" only the requested range by upper-casing it (UTF-16 offsets).
        text = documents.get(params["textDocument"]["uri"], "")
        r = params["range"]
        def pos_to_idx(pos):
            lines = text.split("\n")
            line = min(pos["line"], len(lines) - 1)
            offset = sum(len(l) + 1 for l in lines[:line])
            units = 0
            for idx, ch in enumerate(lines[line]):
                if units >= pos["character"]:
                    return offset + idx
                units += 2 if ord(ch) > 0xFFFF else 1
            return offset + len(lines[line])
        start, end = pos_to_idx(r["start"]), pos_to_idx(r["end"])
        piece = text[start:end]
        formatted = piece.upper()
        edits = [] if formatted == piece else [{"range": r, "newText": formatted}]
        send({"jsonrpc": "2.0", "id": ident, "result": edits})
    elif method == "textDocument/onTypeFormatting":
        # On `;`, spaces around `=` on that line; on `\n`, indents the line with `tabSize` spaces.
        text = documents.get(params["textDocument"]["uri"], "")
        at = params["position"]
        ch = params["ch"]
        lines = text.split("\n")
        line_no = at["line"]
        edits = []
        if ch == ";" and line_no < len(lines):
            line = lines[line_no]
            formatted = re.sub(r"\s*=\s*", " = ", line)
            if formatted != line:
                utf16_len = sum(2 if ord(c) > 0xFFFF else 1 for c in line)
                edits = [{"range": span(line_no, 0, utf16_len), "newText": formatted}]
        elif ch == "\n" and line_no < len(lines):
            opts = params.get("options", {})
            indent = " " * opts.get("tabSize", 4) if opts.get("insertSpaces", True) else "\t"
            edits = [{"range": span(line_no, 0, 0), "newText": indent}]
        send({"jsonrpc": "2.0", "id": ident, "result": edits})
    elif method in ("textDocument/references", "textDocument/prepareRename", "textDocument/rename"):
        uri, at = params["textDocument"]["uri"], params["position"]
        word = word_at(documents.get(uri, ""), at["line"], at["character"])
        if word is None:
            # Nothing to find; and nothing that can be renamed.
            if method == "textDocument/references":
                send({"jsonrpc": "2.0", "id": ident, "result": []})
            else:
                send({"jsonrpc": "2.0", "id": ident, "error": {"code": -32602, "message": "not a name"}})
        elif method == "textDocument/prepareRename":
            send({"jsonrpc": "2.0", "id": ident, "result": span(at["line"], word[1], word[2])})
        elif method == "textDocument/references":
            send({"jsonrpc": "2.0", "id": ident, "result": [
                {"uri": where, "range": place} for where, place in occurrences(word[0], uri, False)]})
        elif params["newName"] == "moved":
            # A rename that would also move a file.
            send({"jsonrpc": "2.0", "id": ident, "result": {"documentChanges": [
                {"kind": "rename", "oldUri": uri, "newUri": uri + ".moved"}]}})
        else:
            changes = {}
            for where, place in occurrences(word[0], uri, True):
                changes.setdefault(where, []).append({"range": place, "newText": params["newName"]})
            if params["newName"] in ("versioned", "outdated"):
                # With the version of each document it has open, and null
                # for the rest; "outdated" claims the version before.
                back = 1 if params["newName"] == "outdated" else 0
                send({"jsonrpc": "2.0", "id": ident, "result": {"documentChanges": [
                    {"textDocument": {"uri": where, "version": versions[where] - back if where in versions else None},
                     "edits": edits} for where, edits in changes.items()]}})
            else:
                send({"jsonrpc": "2.0", "id": ident, "result": {"changes": changes}})
    elif method == "textDocument/documentSymbol":
        # Every "def name" is a function; an indented one is inside the last that was not.
        symbols = []
        for number, line in enumerate(documents.get(params["textDocument"]["uri"], "").split("\n")):
            found = re.match(r"(\s*)def (\w+)", line)
            if not found:
                continue
            symbol = {"name": found.group(2), "kind": 12, "range": span(number, 0, len(line)),
                      "selectionRange": span(number, found.start(2), found.end(2)), "children": []}
            if found.group(1) and symbols:
                symbol["kind"] = 6
                symbols[-1]["children"].append(symbol)
            else:
                symbols.append(symbol)
        send({"jsonrpc": "2.0", "id": ident, "result": symbols})
    elif method == "textDocument/signatureHelp":
        # Inside the last unclosed bracket of the line: `call(first, second)`.
        at = params["position"]
        lines = documents.get(params["textDocument"]["uri"], "").split("\n")
        before = lines[at["line"]][:at["character"]] if at["line"] < len(lines) else ""
        opened = before.rfind("(")
        if opened < 0 or ")" in before[opened:]:
            send({"jsonrpc": "2.0", "id": ident, "result": None})
        else:
            send({"jsonrpc": "2.0", "id": ident, "result": {
                "signatures": [{"label": "call(first, second)", "documentation": "Calls it.",
                                "parameters": [{"label": "first"}, {"label": "second"}]}],
                "activeSignature": 0, "activeParameter": before[opened:].count(",")}})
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
    elif method == "test/stopReading":
        import time
        time.sleep(600)
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": ident, "result": None})
    elif method == "exit":
        sys.exit(0)
    elif method is not None and ident is not None:
        # Asked for something it does not do: it says so, as servers do.
        send({"jsonrpc": "2.0", "id": ident, "error": {"code": -32601, "message": "no such method"}})
