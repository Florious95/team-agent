"""M52 scripted Agent Client Protocol (version 1) peer over stdio. Provider neutral, no network.

Install a copy (with a shebang) under any public command name. Beside that copy:
- `acp.json` scripts it (optional, read again at every prompt);
- `acp.log` receives one JSON line per start ({"argv", "cwd", "env_keys"}), inbound frame
  ({"in"}), team-tool result ({"tool"}), overlapping prompt ({"overlap"}) and exit ({"exit"});
- `sessions/<id>.json` keeps prompts, so `session/load` in a new process replays them.

acp.json keys, all optional:
  version     text printed for `--version` (default "0.0.0")
  protocol    protocolVersion answered (default 1)
  load        loadSession capability (default true)
  login       true: session/new and session/load are refused with "Authentication required"
  model       models.currentModelId in session answers; null leaves models out (default "m1")
  ignore_eof  true: closed stdin does not end the process, only a signal does
  turns       one step list per prompt of this process; the last entry repeats

Steps, in order (default: one message chunk, then stop):
  {"update": {...}}                          session/update with this update body
  {"replay": {...}}                          the same, marked _meta.isReplay
  {"notify": {"method": M, "params": {...}}} any notification; sessionId is filled in
  {"permission": [options]}                  session/request_permission, waits for the answer;
                                             a refused or cancelled answer ends the turn "cancelled"
  {"request": {"method": M, "params": {...}}} any other request, waits for the answer
  {"tool": {"name": N, "arguments": {...}}}  tools/call on the first MCP server offering N
  {"wait": "name"}                           until a file of that name exists beside the program
  {"stop": "end_turn"} | {"error": "text"}   answer the prompt
  {"silent": true}                           never answer the prompt
"""
import json
import os
import queue
import subprocess
import sys
import threading
import time
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
LOCK = threading.Lock()
CHUNK = {"update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ok"}}}
DEFAULT = [CHUNK, {"stop": "end_turn"}]


def beside(*name):
    return os.path.join(HERE, *name)


def log(**entry):
    entry.update(pid=os.getpid(), t=time.time())
    with LOCK, open(beside("acp.log"), "a") as f:
        f.write(json.dumps(entry) + "\n")


def script():
    try:
        with open(beside("acp.json")) as f:
            return json.load(f)
    except FileNotFoundError:
        return {}


class Refused(Exception):
    pass


class Mcp:
    """One stdio MCP server, started and handshaken like a real client does."""

    def __init__(self, spec):
        env = dict(os.environ)
        env.update({item["name"]: item["value"] for item in spec.get("env", [])})
        self.child = subprocess.Popen([spec["command"], *spec.get("args", [])], env=env, text=True,
                                      stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        self.next = 0
        self.call("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                 "clientInfo": {"name": "fake-acp", "version": "1"}})
        self.write({"jsonrpc": "2.0", "method": "notifications/initialized"})
        self.tools = [tool["name"] for tool in self.call("tools/list", {})["result"]["tools"]]

    def write(self, frame):
        self.child.stdin.write(json.dumps(frame) + "\n")
        self.child.stdin.flush()

    def call(self, method, params):
        self.next += 1
        self.write({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params})
        for line in self.child.stdout:
            frame = json.loads(line)
            if frame.get("id") == self.next:
                return frame
        raise Refused("MCP server closed")


class Peer:
    def __init__(self):
        self.answers = {}
        self.mcp = []
        self.session = None
        self.turn = 0
        self.busy = threading.Lock()

    def send(self, frame):
        with LOCK:
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", **frame}) + "\n")
            sys.stdout.flush()

    def update(self, body, replay=False):
        params = {"sessionId": self.session, "update": body}
        if replay:
            params["_meta"] = {"isReplay": True}
        self.send({"method": "session/update", "params": params})

    def ask(self, method, params):
        key = f"peer-{uuid.uuid4()}"
        self.answers[key] = queue.Queue()
        self.send({"id": key, "method": method, "params": {"sessionId": self.session, **params}})
        return self.answers[key].get()

    def open(self, method, params):
        conf = script()
        if conf.get("login"):
            raise Refused("Authentication required")
        if not os.path.isabs(params.get("cwd", "")) or not isinstance(params.get("mcpServers"), list):
            raise Refused("cwd and mcpServers are required")
        history = []
        if method == "session/load":
            self.session = params["sessionId"]
            try:
                with open(beside("sessions", self.session + ".json")) as f:
                    history = json.load(f)
            except FileNotFoundError:
                raise Refused("unknown session")
        else:
            self.session = str(uuid.uuid4())
            self.save([])
        self.mcp = [Mcp(spec) for spec in params["mcpServers"]]
        for text in history:
            content = {"type": "text", "text": text}
            self.update({"sessionUpdate": "user_message_chunk", "content": content}, replay=True)
            self.update({"sessionUpdate": "agent_message_chunk", "content": content}, replay=True)
        model = conf.get("model", "m1")
        result = {} if model is None else {"models": {"currentModelId": model, "availableModels": []}}
        return result if method == "session/load" else {"sessionId": self.session, **result}

    def save(self, history):
        os.makedirs(beside("sessions"), exist_ok=True)
        with open(beside("sessions", self.session + ".json"), "w") as f:
            json.dump(history, f)

    def prompt(self, frame):
        if self.busy.locked():
            log(overlap=frame["id"])
        with self.busy:
            try:
                outcome = self.play(frame)
            except Exception as error:  # noqa: BLE001
                outcome = {"error": {"code": -32000, "message": str(error)}}
        if outcome:
            self.send({"id": frame["id"], **outcome})

    def play(self, frame):
        with open(beside("sessions", self.session + ".json")) as f:
            history = json.load(f)
        self.save(history + ["".join(part.get("text", "") for part in frame["params"]["prompt"])])
        turns = script().get("turns") or [DEFAULT]
        steps = turns[min(self.turn, len(turns) - 1)]
        self.turn += 1
        for step in steps:
            (kind, value), = step.items()
            if kind in ("update", "replay"):
                self.update(value, replay=kind == "replay")
            elif kind == "notify":
                self.send({"method": value["method"], "params": {"sessionId": self.session, **value.get("params", {})}})
            elif kind == "permission":
                answer = self.ask("session/request_permission", {"toolCall": {"toolCallId": "t1"}, "options": value})
                chosen = answer.get("result", {}).get("outcome", {}).get("optionId")
                if not any(o["optionId"] == chosen and o["kind"].startswith("allow") for o in value):
                    return {"result": {"stopReason": "cancelled"}}
            elif kind == "request":
                self.ask(value["method"], value.get("params", {}))
            elif kind == "tool":
                server = next(s for s in self.mcp if value["name"] in s.tools)
                log(tool=server.call("tools/call", value))
            elif kind == "wait":
                while not os.path.exists(beside(value)):
                    time.sleep(0.02)
            elif kind == "stop":
                return {"result": {"stopReason": value}}
            elif kind == "error":
                return {"error": {"code": -32000, "message": value}}
            elif kind == "silent":
                return None
            else:
                raise Refused(f"unknown step {kind}")
        return {"result": {"stopReason": "end_turn"}}

    def handle(self, frame):
        method = frame["method"]
        if method == "initialize":
            conf = script()
            return {"protocolVersion": conf.get("protocol", 1), "authMethods": [],
                    "agentCapabilities": {"loadSession": conf.get("load", True)}}
        if method in ("session/new", "session/load"):
            return self.open(method, frame["params"])
        raise Refused(f"unsupported method {method}")

    def serve(self):
        for line in sys.stdin:
            if not line.strip():
                continue
            frame = json.loads(line)
            log(**{"in": frame})
            if "method" not in frame:
                if frame.get("id") in self.answers:
                    self.answers.pop(frame["id"]).put(frame)
            elif frame["method"] == "session/prompt":
                threading.Thread(target=self.prompt, args=(frame,), daemon=True).start()
            elif "id" in frame:
                try:
                    self.send({"id": frame["id"], "result": self.handle(frame)})
                except Exception as error:  # noqa: BLE001
                    self.send({"id": frame["id"], "error": {"code": -32000, "message": str(error)}})
        while script().get("ignore_eof"):
            time.sleep(0.1)
        for server in self.mcp:
            server.child.stdin.close()
            try:
                server.child.wait(5)
            except subprocess.TimeoutExpired:
                server.child.kill()


def main():
    log(argv=sys.argv[1:], cwd=os.getcwd(), env_keys=sorted(os.environ))
    if "--version" in sys.argv[1:]:
        print(script().get("version", "0.0.0"))
        return
    Peer().serve()
    log(exit=0)


if __name__ == "__main__":
    main()
