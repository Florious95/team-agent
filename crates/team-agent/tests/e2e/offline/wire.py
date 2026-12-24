"""One fixture-owned HTTP recorder; script decisions are per request, not per TCP connection."""
import http.server
import json
import re
import socket
import threading
import time
from dataclasses import dataclass
from typing import Optional

from protocols import encode


@dataclass
class Reply:
    text: str = ""
    tool: str = ""
    args: Optional[dict] = None
    namespace: str = ""
    call_id: str = ""
    delay_ms: int = 0
    hold: Optional[threading.Event] = None


def scrub(value):
    if isinstance(value, dict):
        protected = r"(?:^|[-_])token$|secret|authorization|api[-_]key|password|cookie"
        return {k: ("<redacted>" if re.search(protected, k, re.I) else scrub(v)) for k, v in value.items()}
    if isinstance(value, list):
        return [scrub(v) for v in value]
    if isinstance(value, str):
        return value.replace("m35-fixture-only", "<fixture>")
    return value


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        models = self.server.models if self.path == "/v1/models" else None
        body = json.dumps(dict(object="list", data=[dict(id=m, object="model") for m in models])).encode() if models else b""
        self.send_response(204 if self.path == "/health" else 200 if models else 404)
        if models:
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        try:
            size = int(self.headers["Content-Length"])
            if not 0 < size <= 4 * 1024 * 1024:
                raise ValueError("invalid request length")
            request = dict(at_ns=time.monotonic_ns(), path=self.path, headers=scrub(dict(self.headers)),
                           body=scrub(json.loads(self.rfile.read(size))))
            self.server.records.append(request)
            reply = self.server.script(request)
            payload = encode(request, reply)
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            if reply.hold and not reply.hold.wait(60):
                raise TimeoutError("stream not released")
            if reply.delay_ms:
                time.sleep(reply.delay_ms / 1000)
            request["sent_ns"] = time.monotonic_ns()
            self.wfile.write(payload)
        except Exception as exc:
            if self.server.error is None:
                self.server.error = exc
            self.close_connection = True


class Wire(http.server.ThreadingHTTPServer):
    def __init__(self, fd):
        listener = socket.socket(fileno=fd)
        super().__init__(listener.getsockname(), Handler, bind_and_activate=False)
        self.socket.close()
        self.socket = listener
        self.records = []
        self.error = None
        self.script = None
        self.models = ()  # ids a lane wants listed at /v1/models
        self.thread = threading.Thread(target=self.serve_forever, args=(0.05,), daemon=True)
        self.thread.start()

    def check(self):
        if self.error:
            raise self.error
        if not self.thread.is_alive():
            raise RuntimeError("mock exited")

    def diagnostic(self):
        # Keep full requests only in sandbox memory. Never print transcripts or header values.
        return [dict(path=r["path"].partition("?")[0], at_ns=r["at_ns"], sent_ns=r.get("sent_ns"),
                     headers=list(r["headers"]), fields=list(r["body"]),
                     model=r["body"].get("model"), tools=[
                         t.get("name", t.get("function", {}).get("name")) for t in r["body"].get("tools", [])],
                     roles=[x.get("role", x.get("type")) for x in
                            r["body"].get("messages", r["body"].get("input", [])) if isinstance(x, dict)])
                for r in self.records]
