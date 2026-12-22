"""Fake Anthropic upstream: answers /v1/messages with a short SSE stream + usage."""
import json, sys
from http.server import ThreadingHTTPServer, BaseHTTPRequestHandler

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def do_POST(self):
        n = int(self.headers.get("content-length", 0))
        body = self.rfile.read(n)
        try:
            req = json.loads(body)
        except Exception:
            req = {}
        size = len(body)
        usage = {"input_tokens": 50, "cache_creation_input_tokens": 1000,
                 "cache_read_input_tokens": max(0, size // 4 - 1000), "output_tokens": 5}
        msg = {"id": "msg_fake", "type": "message", "role": "assistant", "model": req.get("model", "claude"),
               "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn", "stop_sequence": None,
               "usage": usage}
        if req.get("stream"):
            ev = []
            m0 = dict(msg, content=[], stop_reason=None, usage=dict(usage, output_tokens=1))
            ev.append(("message_start", {"type": "message_start", "message": m0}))
            ev.append(("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}))
            ev.append(("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ok"}}))
            ev.append(("content_block_stop", {"type": "content_block_stop", "index": 0}))
            ev.append(("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": None}, "usage": {"output_tokens": 5}}))
            ev.append(("message_stop", {"type": "message_stop"}))
            out = "".join(f"event: {e}\ndata: {json.dumps(d)}\n\n" for e, d in ev).encode()
            ctype = "text/event-stream"
        else:
            out = json.dumps(msg).encode(); ctype = "application/json"
        self.send_response(200)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
