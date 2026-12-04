"""A scripted stand-in for a local model server, to try Omnix with no model.

It speaks the OpenAI-compatible routes Omnix's `local` provider uses, on
Ollama's port by default:

- `GET /v1/models` lists one model, `qwen3:8b`.
- `POST /v1/chat/completions` answers 404 for any other model, as Ollama
  does for a model it has not pulled. For `qwen3:8b`, when tools are
  offered and the request holds no tool result yet, it answers one
  `read_file {"path": "notes.txt"}` call; otherwise the text
  `Hello from the scripted model.` Each answer reports 120 prompt tokens
  and 8 completion tokens, streamed or not as the request asks.

Each request is logged to stderr. Standard library only.

Usage: python scripts/standin_model.py [--port 11434]
"""
import argparse
import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MODEL = "qwen3:8b"
TEXT = "Hello from the scripted model."
USAGE = {"prompt_tokens": 120, "completion_tokens": 8, "total_tokens": 128}


def reply(body):
    """The assistant message for a chat request: a tool call or the text."""
    asked_tools = bool(body.get("tools")) and body.get("tool_choice") != "none"
    has_result = any(m.get("role") == "tool" for m in body.get("messages", []))
    if asked_tools and not has_result:
        call = {
            "id": "call_1",
            "type": "function",
            "function": {"name": "read_file", "arguments": json.dumps({"path": "notes.txt"})},
        }
        return {"role": "assistant", "content": None, "tool_calls": [call]}, "tool_calls"
    return {"role": "assistant", "content": TEXT}, "stop"


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

    def send_json(self, status, value):
        data = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        print(f"GET {self.path}", file=sys.stderr, flush=True)
        if self.path == "/v1/models":
            self.send_json(200, {"object": "list", "data": [{"id": MODEL, "object": "model", "owned_by": "standin"}]})
        else:
            self.send_json(404, {"error": {"message": "not found"}})

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = json.loads(self.rfile.read(length) or b"{}")
        print(f"POST {self.path} model={body.get('model')}", file=sys.stderr, flush=True)
        if self.path != "/v1/chat/completions":
            self.send_json(404, {"error": {"message": "not found"}})
            return
        if body.get("model") != MODEL:
            self.send_json(404, {"error": {"message": f"model \"{body.get('model')}\" not found, try pulling it first"}})
            return
        message, finish = reply(body)
        if not body.get("stream"):
            self.send_json(200, {
                "id": "chatcmpl-standin",
                "object": "chat.completion",
                "model": MODEL,
                "choices": [{"index": 0, "message": message, "finish_reason": finish}],
                "usage": USAGE,
            })
            return
        delta = {"role": "assistant"}
        if "tool_calls" in message:
            delta["tool_calls"] = [dict(message["tool_calls"][0], index=0)]
        else:
            delta["content"] = message["content"]
        chunks = [
            {"choices": [{"index": 0, "delta": delta, "finish_reason": None}]},
            {"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]},
            {"choices": [], "usage": USAGE},
        ]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for chunk in chunks:
            chunk.update({"id": "chatcmpl-standin", "object": "chat.completion.chunk", "model": MODEL})
            self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
        self.wfile.write(b"data: [DONE]\n\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--port", type=int, default=11434)
    args = parser.parse_args()
    server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    print(f"stand-in model server on http://127.0.0.1:{args.port}", file=sys.stderr, flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
