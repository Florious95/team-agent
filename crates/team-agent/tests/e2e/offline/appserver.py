"""Shared codex 0.179.0 app-server client and fixtures for the M39 lanes (sandbox side only)."""
import base64
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import threading
import time

from wire import Reply

MCP_FIXTURE = r'''
import json, os, sys, time
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    meth, res = m.get("method"), None
    if meth == "initialize":
        res = {"protocolVersion": m["params"].get("protocolVersion", "2025-06-18"), "capabilities": {"tools": {}},
               "serverInfo": {"name": "m39fix", "version": "1"}}
    elif meth == "tools/list":
        res = {"tools": [{"name": "ping", "description": "Return a diagnostic.", "inputSchema": {"type": "object", "properties": {}}},
                         {"name": "hold", "description": "Block until released.", "inputSchema": {"type": "object", "properties": {}}}]}
    elif meth == "tools/call":
        with open(os.environ["M39_MCP_LOG"], "a") as f:
            f.write(json.dumps(m["params"]) + "\n")
        if m["params"]["name"] == "hold":
            open("holding", "w").close()
            while not os.path.exists("go"):
                time.sleep(0.05)
        res = {"content": [{"type": "text", "text": "M39_MCP_OK"}]}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], **({"result": res} if res is not None else
          {"error": {"code": -32601, "message": str(meth)}})}), flush=True)
'''


def text_of(item):
    c = item.get("content")
    if isinstance(c, str):
        return c
    return "".join(p.get("text", "") for p in c or [] if isinstance(p, dict))


def configure(case, mcp=True):
    home = case.root / "codex"
    case.env.update(CODEX_HOME=str(home))
    (case.root / "mcpfix.py").write_text(MCP_FIXTURE)
    block = ""
    if mcp:
        block = (f'[mcp_servers.fixture]\ncommand = "{sys.executable}"\nargs = ["-I", "{case.root / "mcpfix.py"}"]\n'
                 f'env = {{ M39_MCP_LOG = "{case.root / "mcp.log"}" }}\ndefault_tools_approval_mode = "approve"\n')
    (home / "config.toml").write_text(f'''model = "gpt-5.5"
model_provider = "fixture"
check_for_update_on_startup = false
[notice.model_migrations]
"gpt-5.5" = "gpt-6-sol"
[analytics]
enabled = false
[feedback]
enabled = false
[projects.{json.dumps(str(case.work))}]
trust_level = "trusted"
[model_providers.fixture]
name = "fixture"
base_url = "{case.base}/v1"
wire_api = "responses"
supports_websockets = false
''' + block)


class Mock:
    """Responses mock keyed by the last `M39:<MARK>` user text. Rules return a Reply or None."""

    def __init__(self, case):
        self.rules, self.requests = {}, []
        self.lock = threading.Lock()
        case.wire.script = self.script

    def script(self, request):
        body = request["body"]
        items = body.get("input", [])
        marks = [text_of(x).split("M39:", 1)[1].split()[0] for x in items
                 if x.get("role") == "user" and "M39:" in text_of(x)]
        mark = marks[-1] if marks else None
        last = items[-1] if items else {}
        with self.lock:
            self.requests.append(dict(mark=mark, last=last.get("type"),
                                      users=[text_of(x)[:200] for x in items if x.get("role") == "user"][-4:]))
        if last.get("type") == "function_call_output":
            return Reply(text="R_TOOLDONE")
        rule = self.rules.get(mark)
        reply = rule(body) if rule else None
        return reply or Reply(text="R_" + str(mark))

    def count(self):
        with self.lock:
            return len(self.requests)


def hold_once(text, event):
    used = []

    def rule(body):
        if used or not body.get("tools"):
            return None
        used.append(1)
        return Reply(text=text, hold=event)
    return rule


def tool_once(namespace, name, args=None, call_id=None):
    used = []

    def rule(body):
        if used:
            return None
        used.append(1)
        return Reply(tool=name, namespace=namespace, args=args or {}, call_id=call_id or "call_" + name)
    return rule


class WS:
    def __init__(self, sock):
        self.sock, self.rest, self.lock = sock, b"", threading.Lock()
        key = base64.b64encode(os.urandom(16)).decode()
        sock.sendall((f"GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                      f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
        while b"\r\n\r\n" not in self.rest:
            chunk = sock.recv(4096)
            if not chunk:
                break
            self.rest += chunk
        head, _, self.rest = self.rest.partition(b"\r\n\r\n")
        self.status = head.decode(errors="replace").split("\r\n", 1)[0]

    def _recv(self, n):
        while len(self.rest) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise EOFError
            self.rest += chunk
        out, self.rest = self.rest[:n], self.rest[n:]
        return out

    def _send(self, op, data):
        mask, n = os.urandom(4), len(data)
        head = bytes([0x80 | op]) + (bytes([0x80 | n]) if n < 126 else
                                      bytes([0x80 | 126]) + struct.pack(">H", n) if n < 65536 else
                                      bytes([0x80 | 127]) + struct.pack(">Q", n))
        with self.lock:
            self.sock.sendall(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))

    def write(self, text):
        self._send(1, text.encode())

    def read(self):
        parts = []
        while True:
            b0, b1 = self._recv(2)
            n = b1 & 0x7F
            n = struct.unpack(">H", self._recv(2))[0] if n == 126 else struct.unpack(">Q", self._recv(8))[0] if n == 127 else n
            data = self._recv(n)
            op = b0 & 0x0F
            if op == 9:
                self._send(10, data)
            elif op == 8:
                raise EOFError
            elif op in (0, 1, 2):
                parts.append(data)
                if b0 & 0x80:
                    return b"".join(parts).decode()

    def close(self):
        try:
            self._send(8, b"\x03\xe8")
        except OSError:
            pass
        self.sock.close()


class Client:
    """JSON-RPC over a Popen (JSONL) or a WS. Server requests are answered by `answer(msg)`."""

    def __init__(self, transport, answer=None):
        self.t, self.next_id, self.pending, self.events = transport, 1, {}, []
        self.answer = answer or (lambda msg: None)
        self.cv = threading.Condition()
        self.closed = False
        threading.Thread(target=self._reader, daemon=True).start()

    def _write(self, obj):
        text = json.dumps(obj)
        if isinstance(self.t, WS):
            self.t.write(text)
        else:
            self.t.stdin.write(text + "\n")
            self.t.stdin.flush()

    def _reader(self):
        try:
            while True:
                raw = self.t.read() if isinstance(self.t, WS) else self.t.stdout.readline()
                if not raw:
                    break
                if not raw.strip():
                    continue
                msg = json.loads(raw)
                with self.cv:
                    if "id" in msg and "method" not in msg:
                        self.pending[msg["id"]] = msg
                    else:
                        self.events.append(msg)
                    self.cv.notify_all()
                if "method" in msg and "id" in msg:
                    reply = self.answer(msg)
                    if reply is not None:
                        self._write({"id": msg["id"], "result": reply})
        except (EOFError, OSError, ValueError):
            pass
        with self.cv:
            self.closed = True
            self.cv.notify_all()

    def request(self, method, params=None, timeout=20):
        rid = self.next_id
        self.next_id += 1
        self._write({"id": rid, "method": method, "params": params or {}})
        end = time.monotonic() + timeout
        with self.cv:
            while rid not in self.pending:
                if self.closed or time.monotonic() > end:
                    raise TimeoutError(method + " unanswered")
                self.cv.wait(0.1)
            return self.pending.pop(rid)

    def notify(self, method):
        self._write({"method": method})

    def mark(self):
        with self.cv:
            return len(self.events)

    def wait(self, pred, timeout=20, since=0):
        end = time.monotonic() + timeout
        with self.cv:
            while True:
                for event in self.events[since:]:
                    if pred(event):
                        return event
                if self.closed or time.monotonic() > end:
                    return None
                self.cv.wait(0.1)

    def methods(self, since=0):
        with self.cv:
            return [e.get("method") for e in self.events[since:]]


def spawn(case, *args):
    return subprocess.Popen(["codex", "app-server", *args], env=case.env, cwd=case.work, text=True, bufsize=1,
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)


def init(client, name="m39-lane"):
    reply = client.request("initialize", {"clientInfo": {"name": name, "title": None, "version": "0"},
                                          "capabilities": {"experimentalApi": True, "requestAttestation": False}})
    client.notify("initialized")
    return reply


def text_input(text):
    return [{"type": "text", "text": text, "text_elements": []}]


def start_thread(client, case, **extra):
    params = dict(cwd=str(case.work), model="gpt-5.5", approvalPolicy="never", sandbox="danger-full-access")
    params.update(extra)
    return client.request("thread/start", params)["result"]["thread"]["id"]


def completed(turn_id=None):
    return lambda e: e.get("method") == "turn/completed" and (
        turn_id is None or e["params"]["turn"]["id"] == turn_id)


def user_item(marker):
    return lambda e: (e.get("method") == "item/started" and e["params"]["item"].get("type") == "userMessage"
                      and marker in json.dumps(e["params"]["item"]))


def uds_client(path, answer=None):
    sock = socket.socket(socket.AF_UNIX)
    sock.connect(str(path))
    ws = WS(sock)
    if not ws.status.startswith("HTTP/1.1 101"):
        raise RuntimeError("websocket upgrade refused: " + ws.status)
    return Client(ws, answer)
