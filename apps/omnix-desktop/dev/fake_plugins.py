"""The `/plugins` routes for dev/fake_server.py (`docs/omnix.md` 4.17): the real `hello` plugin's bundle, read from plugins/hello/ui so
the dev page loads exactly what the crate embeds, with the same rows,
settings, enable and disable shapes `omnix serve` answers. Stdlib only.

With OMNIX_FAKE_TAB=1 in its environment the list also holds Deck, a bundle written here that declares a sidebar `tab` drawing
sixty rows, so a test sees the tab strip, the body swap and a frame that
scrolls inside; without it the list is hello alone, as every other test
reads it.
"""
import json
import mimetypes
import os
import tomllib
from pathlib import Path

HELLO = Path(__file__).resolve().parents[3] / "plugins" / "hello"
BUNDLE = HELLO / "ui"
# The crate's own version; the name, description and tool below are the
# crate's too, which test_fake_server.py checks against src/lib.rs.
VERSION = tomllib.loads((HELLO / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
FILES = {"manifest.json", "plugin.js", "plugin.css", "assets/icon.svg", "assets/smile.svg", "assets/spark.svg"}
TYPES = {".js": "text/javascript; charset=utf-8", ".css": "text/css; charset=utf-8",
         ".json": "application/json", ".svg": "image/svg+xml"}

state = {"enabled": True, "settings": {"greeting": "Hello"}}
# The sessions hello drives, as `GET /plugins/hello/owns/<session>` answers.
OWNED = {"hello-echo-demo"}

DECK = os.environ.get("OMNIX_FAKE_TAB") == "1"
deck = {"enabled": True}
DECK_FILES = {
    "manifest.json": json.dumps({"id": "deck", "script": "plugin.js"}),
    # Its frame says whether its tab is shown on its root, for the tests.
    "plugin.js": """window.omnix.plugins.register({
  id: "deck",
  tab: { title: "Deck", render(el, api) {
    // Opens the hello echo session, which Deck's `owns` answers as its own.
    const open = document.createElement("button");
    open.className = "deck-open";
    open.textContent = "Open the echo session";
    open.addEventListener("click", () => api.openSession("hello-echo-demo"));
    el.append(open);
    for (let i = 1; i <= 60; i += 1) {
      const row = document.createElement("p");
      row.className = "deck-row";
      row.textContent = "Deck row " + i;
      el.append(row);
    }
    api.onVisible((visible) => { el.dataset.visible = String(visible); });
  } },
});
""",
}


def _deck_row():
    return {"id": "deck", "name": "Deck", "version": "0.1.0", "description": "A roster in a sidebar tab.",
            "enabled": deck["enabled"], "ui": json.loads(DECK_FILES["manifest.json"]), "log_kinds": [], "tools": []}


def _row():
    manifest = json.loads((BUNDLE / "manifest.json").read_text(encoding="utf-8"))
    return {
        "id": "hello",
        "name": "Hello",
        "version": VERSION,
        "description": "The example plugin: a greeting route, an echo tool and a heartbeat.",
        "enabled": state["enabled"],
        "ui": manifest,
        "log_kinds": ["hello.echoed"],
        "tools": [{"name": "hello_echo", "description": "Echoes the text back and notes it in the session's log.",
                   "input_schema": {"type": "object", "properties": {"text": {"type": "string"}},
                                    "required": ["text"], "additionalProperties": False}},
                  {"name": "hello_ask", "description": "Asks another session and waits for its turn to finish.",
                   "input_schema": {"type": "object", "properties": {
                       "text": {"type": "string"}, "session": {"type": "string"}, "title": {"type": "string"},
                       "tools": {"type": "array", "items": {"type": "string"}}},
                                    "required": ["text"], "additionalProperties": False}}],
    }


def _not_found(handler):
    """A bodiless 404, as `omnix serve` answers its own."""
    handler.send_response(404)
    handler._cors()
    handler.send_header("Content-Length", "0")
    handler.end_headers()


def handle(handler, method, body=None):
    """Answers one request whose path starts with /plugins; True when it did."""
    path, _, query = handler.path.partition("?")
    parts = [p for p in path.split("/") if p]
    if parts == ["plugins"] and method == "GET":
        handler._send_json(200, [_row(), *([_deck_row()] if DECK else [])])
        return True
    if DECK and len(parts) >= 3 and parts[1] == "deck":
        _deck(handler, method, parts[2:])
        return True
    if len(parts) < 3 or parts[1] != "hello":
        _not_found(handler)
        return True
    rest = parts[2:]
    if method == "POST" and rest in (["enable"], ["disable"]):
        state["enabled"] = rest == ["enable"]
        handler._send_json(200, {"id": "hello", "enabled": state["enabled"]})
    elif rest == ["settings"] and method == "GET":
        handler._send_json(200, state["settings"])
    elif rest == ["settings"] and method == "POST":
        # As the host does: the posted keys over the stored ones, then the
        # merged object checked, so a partial post is accepted.
        if not isinstance(body, dict):
            handler._send_json(400, {"error": "settings must be a JSON object"})
            return True
        merged = {**state["settings"], **body}
        greeting = merged.get("greeting")
        if not isinstance(greeting, str) or not greeting.strip():
            handler._send_json(400, {"error": "greeting must be a non-empty string"})
        else:
            state["settings"] = merged
            handler._send_json(200, merged)
    elif not state["enabled"]:
        _not_found(handler)
    elif rest[0] == "ui" and method == "GET" and "/".join(rest[1:]) in FILES:
        file = "/".join(rest[1:])
        data = (BUNDLE / file).read_bytes()
        handler.send_response(200)
        handler._cors()
        handler.send_header("Content-Type", TYPES.get(Path(file).suffix) or mimetypes.guess_type(file)[0] or "application/octet-stream")
        handler.send_header("Content-Length", str(len(data)))
        handler.end_headers()
        handler.wfile.write(data)
    elif len(rest) == 2 and rest[0] == "owns" and method == "GET":
        # Hello drives the session its echo turn
        # ran in (dev/fake_server.py's HELLO_ECHO_ID) and no other.
        if rest[1] in OWNED:
            handler.send_response(204)
            handler._cors()
            handler.send_header("Content-Length", "0")
            handler.end_headers()
        else:
            handler._send_json(403, {"error": "the hello plugin neither created this session nor started a turn in it"})
    elif rest == ["greet"] and method == "GET":
        name = dict(p.split("=", 1) for p in query.split("&") if "=" in p).get("name", "world")
        handler._send_json(200, {"greeting": f"{state['settings']['greeting']}, {name}"})
    else:
        _not_found(handler)
    return True


def _deck(handler, method, rest):
    """Deck's routes: enable, disable, its settings (none), the session it
    drives (hello's echo session, so its open reaches a real row) and its
    bundle."""
    if method == "POST" and rest in (["enable"], ["disable"]):
        deck["enabled"] = rest == ["enable"]
        handler._send_json(200, {"id": "deck", "enabled": deck["enabled"]})
    elif rest == ["settings"] and method == "GET":
        handler._send_json(200, {})
    elif deck["enabled"] and rest == ["owns", "hello-echo-demo"] and method == "GET":
        handler.send_response(204)
        handler._cors()
        handler.send_header("Content-Length", "0")
        handler.end_headers()
    elif deck["enabled"] and rest[0] == "ui" and method == "GET" and "/".join(rest[1:]) in DECK_FILES:
        file = "/".join(rest[1:])
        data = DECK_FILES[file].encode("utf-8")
        handler.send_response(200)
        handler._cors()
        handler.send_header("Content-Type", TYPES[Path(file).suffix])
        handler.send_header("Content-Length", str(len(data)))
        handler.end_headers()
        handler.wfile.write(data)
    else:
        _not_found(handler)
