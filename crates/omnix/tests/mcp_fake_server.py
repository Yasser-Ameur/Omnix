"""A fake stdio MCP server for Omnix's MCP client tests.

Newline delimited JSON-RPC on stdin and stdout, the MCP specification's
stdio transport. Run by absolute path, never found through PATH. Flags:

  --log PATH       append every message received, one JSON per line
  --fail           exit 3 at once, with a line on stderr
  --hang-init      never answer initialize
  --hang-init-if F never answer initialize while the file F exists
  --exit-on-unknown exit on any message but initialize before initialize
  --slow-init S    answer initialize after S seconds
  --with-quit      list `quit`, which answers and then exits
  --protocol V     answer initialize with protocol version V
  --page N         tools/list pages of N tools (default 2)
  --loop-cursor    tools/list answers the same nextCursor forever
  --instructions T initialize's instructions
  --modern         speak only the stateless revision (2026-07-28): no
                   initialize, `_meta` required on every request,
                   server/discover, subscriptions/listen, resultType;
                   `change` notifies only on a listen stream, `elicit`
                   answers input_required
  --versions V,W   the versions a --modern server supports (2026-07-28)

Tools: echo (readOnlyHint), hang (never answers), big (a long text of
`n` bytes), bigline (one line past 8 MiB), crash (exits mid call),
image (an image block and a text), structured (structuredContent only),
fails (isError), env (the value of an environment variable), change
(sends notifications/tools/list_changed, after which `added` is listed),
delete_all (destructiveHint). Stdlib only.
"""
import json
import os
import sys

args = sys.argv[1:]


def flag(name):
    return name in args


def value(name, default=None):
    if name in args:
        return args[args.index(name) + 1]
    return default


LOG = value("--log")
PAGE = int(value("--page", "2"))
MODERN = flag("--modern")
VERSIONS = value("--versions", "2026-07-28").split(",")
changed = False
listening = None


def log(msg):
    if LOG:
        with open(LOG, "a", encoding="utf-8") as f:
            f.write(json.dumps(msg) + "\n")


def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


def tools():
    listed = [
        {"name": "echo", "description": "Echoes text back.", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}, "annotations": {"readOnlyHint": True}},
        {"name": "hang", "description": "Never answers.", "inputSchema": {"type": "object"}},
        {"name": "big", "description": "A long text.", "inputSchema": {"type": "object", "properties": {"n": {"type": "integer"}}}},
        {"name": "bigline", "description": "One line past the cap.", "inputSchema": {"type": "object"}},
        {"name": "crash", "description": "Exits mid call.", "inputSchema": {"type": "object"}},
        {"name": "image", "description": "An image and a text.", "inputSchema": {"type": "object"}},
        {"name": "structured", "description": "Structured content only.", "inputSchema": {"type": "object"}},
        {"name": "fails", "description": "Answers isError.", "inputSchema": {"type": "object"}},
        {"name": "env", "description": "An environment variable.", "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}}}},
        {"name": "change", "description": "Changes the tool list.", "inputSchema": {"type": "object"}},
        {"name": "delete_all", "description": "Deletes everything.", "inputSchema": {"type": "object"}, "annotations": {"destructiveHint": True}},
    ]
    if flag("--with-quit"):
        listed.append({"name": "quit", "description": "Answers, then exits.", "inputSchema": {"type": "object"}})
    if MODERN:
        listed.append({"name": "elicit", "description": "Asks for input.", "inputSchema": {"type": "object"}})
    if changed:
        listed.append({"name": "added", "description": "Listed after a change.", "inputSchema": {"type": "object"}})
    return listed


def answer(id_, result):
    if MODERN:
        result = {"resultType": "complete", **result}
    send({"jsonrpc": "2.0", "id": id_, "result": result})


def error(id_, code, message, data=None):
    err = {"code": code, "message": message}
    if data is not None:
        err["data"] = data
    send({"jsonrpc": "2.0", "id": id_, "error": err})


def modern_refusal(msg):
    """Why a --modern server refuses a request, as the 2026-07-28 spec
    says it must: -32602 for a missing `_meta` field, -32022 for a version
    it does not support, -32601 for an unknown method (initialize too)."""
    meta = (msg.get("params") or {}).get("_meta") or {}
    version = meta.get("io.modelcontextprotocol/protocolVersion")
    if version is None or "io.modelcontextprotocol/clientCapabilities" not in meta:
        return (-32602, "a required _meta field is missing", None)
    if version not in VERSIONS:
        return (-32022, "Unsupported protocol version", {"supported": VERSIONS, "requested": version})
    if msg.get("method") == "initialize":
        return (-32601, "initialize is not supported; this server speaks " + ", ".join(VERSIONS), None)
    return None


def text(t):
    return {"content": [{"type": "text", "text": t}]}


def call(id_, name, arguments):
    global changed
    if name == "echo":
        answer(id_, text(arguments.get("text", "")))
    elif name == "hang":
        return
    elif name == "big":
        answer(id_, text("x" * int(arguments.get("n", 1000))))
    elif name == "bigline":
        sys.stdout.write('{"jsonrpc":"2.0","id":' + json.dumps(id_) + ',"result":{"content":[{"type":"text","text":"')
        sys.stdout.write("y" * (9 * 1024 * 1024))
        sys.stdout.write('"}]}}\n')
        sys.stdout.flush()
    elif name == "crash":
        sys.stderr.write("fake server crashed on purpose\n")
        sys.stderr.flush()
        os._exit(4)
    elif name == "image":
        answer(id_, {"content": [{"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"}, {"type": "text", "text": "a picture"}]})
    elif name == "structured":
        answer(id_, {"content": [], "structuredContent": {"temperature": 21}})
    elif name == "fails":
        answer(id_, {"content": [{"type": "text", "text": "it went wrong"}], "isError": True})
    elif name == "env":
        answer(id_, text(os.environ.get(arguments.get("name", ""), "<unset>")))
    elif name == "change":
        changed = True
        if not MODERN:
            send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
        elif listening is not None:
            send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed",
                  "params": {"_meta": {"io.modelcontextprotocol/subscriptionId": listening}}})
        answer(id_, text("changed"))
    elif name == "elicit" and MODERN:
        send({"jsonrpc": "2.0", "id": id_, "result": {
            "resultType": "input_required",
            "inputRequests": {"login": {"method": "elicitation/create", "params": {
                "mode": "form", "message": "Your name?",
                "requestedSchema": {"type": "object", "properties": {"name": {"type": "string"}}}}}},
            "requestState": "opaque"}})
    elif name == "added":
        answer(id_, text("the added tool"))
    elif name == "quit":
        answer(id_, text("bye"))
        import threading
        threading.Timer(0.2, lambda: os._exit(0)).start()
    elif name == "delete_all":
        answer(id_, text("deleted"))
    else:
        send({"jsonrpc": "2.0", "id": id_, "error": {"code": -32602, "message": f"unknown tool {name}"}})


def main():
    global listening
    initialized = False
    if flag("--fail"):
        sys.stderr.write("fake server refused to start\n")
        sys.stderr.flush()
        sys.exit(3)
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        msg = json.loads(line)
        log(msg)
        method = msg.get("method")
        id_ = msg.get("id")
        if flag("--exit-on-unknown") and method != "initialize" and not initialized:
            sys.exit(5)
        if method == "initialize":
            initialized = True
        if MODERN and id_ is not None:
            refused = modern_refusal(msg)
            if refused:
                error(id_, *refused)
                continue
            if method == "server/discover":
                result = {"supportedVersions": VERSIONS,
                          "capabilities": {"tools": {"listChanged": True}},
                          "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "fake", "version": "1"}},
                          "ttlMs": 0, "cacheScope": "private"}
                if value("--instructions"):
                    result["instructions"] = value("--instructions")
                answer(id_, result)
                continue
            if method == "subscriptions/listen":
                listening = id_
                send({"jsonrpc": "2.0", "method": "notifications/subscriptions/acknowledged",
                      "params": {"_meta": {"io.modelcontextprotocol/subscriptionId": id_},
                                 "notifications": msg["params"].get("notifications", {})}})
                continue
        if method == "initialize" and flag("--hang-init"):
            continue
        if method == "initialize" and value("--hang-init-if") and os.path.exists(value("--hang-init-if")):
            continue
        if method == "initialize" and value("--slow-init"):
            import time
            time.sleep(float(value("--slow-init")))
        if method == "initialize":
            requested = msg["params"]["protocolVersion"]
            result = {
                "protocolVersion": value("--protocol", requested),
                "capabilities": {"tools": {"listChanged": True}},
                "serverInfo": {"name": "fake", "version": "1"},
            }
            if value("--instructions"):
                result["instructions"] = value("--instructions")
            answer(id_, result)
        elif method == "tools/list":
            if flag("--loop-cursor"):
                answer(id_, {"tools": tools()[:1], "nextCursor": "again"})
                continue
            start = int((msg.get("params") or {}).get("cursor") or 0)
            listed = tools()
            page = {"tools": listed[start:start + PAGE]}
            if MODERN:
                page.update({"ttlMs": 0, "cacheScope": "private"})
            if start + PAGE < len(listed):
                page["nextCursor"] = str(start + PAGE)
            answer(id_, page)
        elif method == "tools/call":
            call(id_, msg["params"]["name"], msg["params"].get("arguments") or {})
        elif method == "ping":
            answer(id_, {})
        elif id_ is not None and "method" in msg:
            send({"jsonrpc": "2.0", "id": id_, "error": {"code": -32601, "message": "not found"}})


main()
