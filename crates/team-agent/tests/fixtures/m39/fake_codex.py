"""M39 scripted stand-in for codex 0.179.0 (`app-server` stdio, `queue`, `--version`, `debug models`).

Behaviour follows STAGE1_CODEX_PROBE.md: JSONL without "jsonrpc", -32600 errors, busy
`turn/start` steering the active turn, experimental `thread/queue/add` (follow-up), and
`codex queue`. Every invocation and inbound frame is appended to `<this dir>/codex.log`
(never to an inherited env path). `<this dir>/busy` keeps the thread busy and
`<this dir>/flood` holds a byte count of agentMessage/delta notifications per turn,
`<this dir>/noqueue` refuses `thread/queue/add`, and `<this dir>/approval` sends an
approval request that nobody answers.
MCP servers from `-c mcp_servers.*`, thread/start `config`, or $CODEX_HOME/config.toml are
started and handshaken (initialize, notifications/initialized, tools/list) like Codex does.
"""
import json
import os
import re
import subprocess
import sys
import threading
import time
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
LOG = os.path.join(HERE, "codex.log")
LOCK = threading.Lock()


def log(**entry):
    entry.update(pid=os.getpid(), t=time.time())
    with LOCK, open(LOG, "a") as f:
        f.write(json.dumps(entry) + "\n")


def toml_value(text):
    text = text.strip()
    try:
        return json.loads(text)
    except ValueError:
        pass
    if text.startswith("{") and text.endswith("}"):
        body = re.sub(r'([A-Za-z0-9_\-]+)\s*=', r'"\1":', text)
        try:
            return json.loads(body)
        except ValueError:
            return {}
    return text.strip('"')


def put(tree, dotted, value):
    parts = dotted.split(".")
    for part in parts[:-1]:
        tree = tree.setdefault(part, {})
    tree[parts[-1]] = value


def mcp_from_config(config):
    servers = {}
    for key, value in (config or {}).items():
        if key == "mcp_servers" and isinstance(value, dict):
            for name, spec in value.items():
                servers.setdefault(name, {}).update(spec or {})
        elif key.startswith("mcp_servers."):
            put(servers.setdefault("__dotted__", {}), key[len("mcp_servers."):], value)
    for name, spec in servers.pop("__dotted__", {}).items():
        servers.setdefault(name, {}).update(spec)
    return servers


def mcp_from_home():
    path = os.path.join(os.environ.get("CODEX_HOME", ""), "config.toml")
    servers, section = {}, None
    try:
        lines = open(path).read().splitlines()
    except OSError:
        return servers
    for line in lines:
        m = re.match(r"\s*\[mcp_servers\.([^\]]+)\]\s*$", line)
        if m:
            section = servers.setdefault(m.group(1).strip('"'), {})
            continue
        if line.strip().startswith("["):
            section = None
        elif section is not None and "=" in line:
            k, v = line.split("=", 1)
            section[k.strip()] = toml_value(v)
    return servers


class Server:
    def __init__(self, argv):
        self.overrides = {}
        it = iter(argv)
        for arg in it:
            if arg in ("-c", "--config"):
                k, _, v = next(it, "").partition("=")
                self.overrides[k] = toml_value(v)
        self.experimental = False
        self.threads = {}
        self.mcp = {}
        self.pending = {}
        self.out = sys.stdout
        self.wlock = threading.Lock()

    def send(self, obj):
        with self.wlock:
            self.out.write(json.dumps(obj) + "\n")
            self.out.flush()

    def note(self, method, **params):
        self.send(dict(method=method, params=params, emittedAtMs=int(time.time() * 1000)))

    def start_mcp(self, config):
        servers = mcp_from_home()
        for source in (mcp_from_config(self.overrides), mcp_from_config(config)):
            for name, spec in source.items():
                servers.setdefault(name, {}).update(spec)
        for name, spec in servers.items():
            if name in self.mcp or not spec.get("command"):
                continue
            env = dict(os.environ)
            env.update({k: str(v) for k, v in (spec.get("env") or {}).items()})
            try:
                child = subprocess.Popen([spec["command"], *[str(a) for a in spec.get("args") or []]], env=env,
                                         stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, bufsize=1)
            except OSError as error:
                log(mcp=name, error=str(error))
                continue
            self.mcp[name] = child

            def rpc(message, child=child):
                child.stdin.write(json.dumps(message) + "\n")
                child.stdin.flush()
                if "id" not in message:
                    return None
                while True:
                    line = child.stdout.readline()
                    if not line:
                        return None
                    reply = json.loads(line)
                    if reply.get("id") == message["id"]:
                        return reply
            init = rpc({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {"elicitation": {}},
                "clientInfo": {"name": "codex-mcp-client", "title": "Codex", "version": "0.179.0"}}})
            rpc({"jsonrpc": "2.0", "method": "notifications/initialized"})
            tools = rpc({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})
            names = [t.get("name") for t in ((tools or {}).get("result") or {}).get("tools", [])]
            log(mcp=name, initialized=bool(init and "result" in init), tools=names)

    def busy(self):
        return os.path.exists(os.path.join(HERE, "busy"))

    def run_turn(self, tid, items):
        turn = str(uuid.uuid4())
        self.note("thread/status/changed", threadId=tid, status={"type": "active", "activeFlags": []})
        self.note("turn/started", threadId=tid, turn={"id": turn, "status": "inProgress", "items": []})
        user = {"type": "userMessage", "id": str(uuid.uuid4()), "content": items}
        self.note("item/started", threadId=tid, turnId=turn, item=user)
        self.note("item/completed", threadId=tid, turnId=turn, item=user)
        if os.path.exists(os.path.join(HERE, "approval")):
            # Nobody is meant to answer: the host must refuse within its bound, never approve.
            self.send({"id": 900, "method": "item/commandExecution/requestApproval", "params": {
                "kind": "command", "threadId": tid, "turnId": turn, "itemId": "call_m39",
                "reason": "M39 unanswered approval", "command": "/bin/zsh -lc 'echo M39'", "cwd": os.getcwd(),
                "availableDecisions": ["accept", "cancel"]}})
        try:
            flood = int(open(os.path.join(HERE, "flood")).read().strip())
        except (OSError, ValueError):
            flood = 0
        chunk = "x" * 4096
        while flood > 0:
            self.note("item/agentMessage/delta", threadId=tid, turnId=turn, itemId="m", delta=chunk)
            flood -= len(chunk)
        reply = {"type": "agentMessage", "id": str(uuid.uuid4()), "text": "R_FAKE"}
        self.note("item/completed", threadId=tid, turnId=turn, item=reply)
        self.note("thread/status/changed", threadId=tid, status={"type": "idle"})
        self.note("turn/completed", threadId=tid, turn={"id": turn, "status": "completed", "items": [reply]})

    def thread(self, tid, cwd):
        return {"id": tid, "sessionId": tid, "cwd": cwd, "ephemeral": False, "cliVersion": "0.179.0",
                "status": {"type": "active", "activeFlags": []} if self.busy() else {"type": "idle"},
                "path": None, "turns": [], "modelProvider": "fixture", "source": "appServer"}

    def handle(self, msg):
        method, params, rid = msg.get("method"), msg.get("params") or {}, msg.get("id")
        if method == "initialize":
            self.experimental = bool((params.get("capabilities") or {}).get("experimentalApi"))
            name = (params.get("clientInfo") or {}).get("name", "client")
            return {"userAgent": f"{name}/0.179.0 (Mac OS 26.5.1; arm64) xterm-256color ({name}; 0)",
                    "codexHome": os.environ.get("CODEX_HOME", ""), "platformFamily": "unix", "platformOs": "macos"}
        if method in ("thread/start", "thread/resume"):
            tid = params.get("threadId") or str(uuid.uuid4())
            cwd = params.get("cwd") or os.getcwd()
            self.threads[tid] = cwd
            log(thread=tid)
            self.start_mcp(params.get("config"))
            if method == "thread/start":
                self.note("thread/started", thread=self.thread(tid, cwd))
            return {"thread": self.thread(tid, cwd), "cwd": cwd, "model": params.get("model") or "gpt-5.5",
                    "modelProvider": "fixture", "approvalPolicy": params.get("approvalPolicy") or "never",
                    "sandbox": {"type": "dangerFullAccess"}, "instructionSources": [], "reasoningEffort": None}
        if method == "thread/loaded/list":
            return {"data": list(self.threads), "nextCursor": None}
        if method == "thread/read":
            tid = params.get("threadId")
            if tid not in self.threads:
                raise ValueError(f"thread not loaded: {tid}")
            return {"thread": self.thread(tid, self.threads[tid])}
        if method == "turn/start":
            tid = params.get("threadId")
            if tid not in self.threads:
                raise ValueError(f"thread not found: {tid}")
            if self.busy():
                return {"turn": {"id": "active-turn", "status": "inProgress", "items": []}}
            threading.Thread(target=self.run_turn, args=(tid, params.get("input") or []), daemon=True).start()
            return {"turn": {"id": str(uuid.uuid4()), "status": "inProgress", "items": []}}
        if method == "turn/steer":
            if not self.busy():
                raise ValueError("no active turn to steer")
            return {"turnId": params.get("expectedTurnId")}
        if method == "thread/queue/add":
            if os.path.exists(os.path.join(HERE, "noqueue")):
                raise ValueError("Invalid request: unknown variant `thread/queue/add`")
            if not self.experimental:
                raise ValueError("thread/queue/add requires the experimentalApi capability")
            tid = params.get("threadId")
            if tid not in self.threads:
                raise ValueError(f"thread not found: {tid}")
            qid = str(uuid.uuid4())
            self.note("thread/queue/changed", threadId=tid)
            if not self.busy():
                threading.Thread(target=self.run_turn, args=(tid, params.get("input") or []), daemon=True).start()
            return {"queuedSubmission": {"id": qid, "input": params.get("input") or [],
                                         "clientUserMessageId": params.get("clientUserMessageId")}}
        if method == "thread/queue/list":
            return {"data": [], "nextCursor": None}
        if method in ("thread/inject_items", "turn/interrupt", "thread/unsubscribe"):
            return {}
        raise ValueError(f"Invalid request: unknown variant `{method}`")

    def serve(self):
        for line in sys.stdin:
            if not line.strip():
                continue
            try:
                msg = json.loads(line)
            except ValueError:
                continue
            log(frame=msg)
            if "id" not in msg or "method" not in msg:
                continue
            try:
                self.send({"id": msg["id"], "result": self.handle(msg)})
            except Exception as error:  # noqa: BLE001
                self.send({"id": msg["id"], "error": {"code": -32600, "message": str(error)}})
        for child in self.mcp.values():
            child.kill()


def split(argv):
    """codex [-c key=value ...] <subcommand> [args]: global overrides may precede the subcommand."""
    i = 0
    while i < len(argv) and argv[i] in ("-c", "--config", "--enable", "--disable"):
        i += 2
    return argv[:i], argv[i:]


def main(argv):
    log(argv=argv, codex_home=os.environ.get("CODEX_HOME"), cwd=os.getcwd(),
        env_keys=sorted(k for k in os.environ if k.startswith(("CODEX_", "TEAM_AGENT_"))))
    overrides, rest = split(argv)
    if rest[:1] == ["--version"]:
        print("codex-cli 0.179.0")
        return 0
    if rest[:2] == ["debug", "models"]:
        print(json.dumps({"models": [{"slug": "gpt-5.5", "display_name": "GPT-5.5", "visibility": "list",
                                      "supported_reasoning_levels": [{"effort": e, "description": e}
                                                                     for e in ("low", "medium", "high")]}]}))
        return 0
    if rest[:1] == ["queue"]:
        args = dict(zip(rest[1::2], rest[2::2]))
        print(f"Queued message q-{uuid.uuid4()} for thread {args.get('--thread')}.")
        return 0
    if rest[:1] == ["app-server"]:
        listen = rest[rest.index("--listen") + 1] if "--listen" in rest else "stdio://"
        if listen not in ("stdio://", ""):
            log(unsupported_listen=listen)
            return 2
        Server(overrides + rest[1:]).serve()
        return 0
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
