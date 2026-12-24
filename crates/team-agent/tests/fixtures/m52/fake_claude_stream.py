"""M52 scripted Claude Code peer: bidirectional `stream-json` over stdio. No network.

Run it with the image installed as `claude`: `claude -I fake_claude_stream.py <claude arguments>`.
Frame shapes and order follow Claude Code 2.1.353 against a mock model. Install `fake_acp.py`
(its MCP client is reused) beside this file. Beside it are also:
- `claude.json` scripts it (optional, read again at every turn);
- `claude.log` receives one JSON line per start ({"argv", "cwd", "env_keys"}), inbound frame
  ({"in"}), connected servers ({"tools"}), team-tool result ({"tool"}), message during a turn ({"overlap"}), message with a used
  uuid ({"duplicate"}), finished step list ({"done"}) and exit ({"exit"});
- `sessions/<id>.json` keeps the user messages of a session. Like the real one, a session exists
  only after its first message, `--resume` needs it and `--session-id` refuses it.

claude.json keys, all optional:
  version      printed for `--version` (default "2.1.353")
  unsupported  an option this version does not know
  initialize   "silent": never answered; "error": answered with an error (seat processes only)
  mcp          false: the configured MCP servers are never started
  models       model ids offered (default ["m1"])
  ignore_eof   true: closed stdin does not end the process, only a signal does
  turns        one step list per turn of this process; the last entry repeats

Steps, in order (default: DEFAULT below). Nothing is implied: a turn emits exactly its steps.
  {"lifecycle": state}   command_lifecycle of this message; {"stranger": state} of another uuid
  {"init": {...}}        system init, with these fields replaced
  {"replay": true}       echo of this message, marked isReplay
  {"text": "..."}        assistant text
  {"frame": {...}}       any frame
  {"request": {...}}     control_request with this body, waits for the answer
  {"tool": {"name": N, "arguments": {...}}}  tools/call on the first MCP server offering N
  {"wait": "name"}       until a file of that name exists beside this file
  {"result": {...}}      result, with these fields replaced
"""
import json
import os
import queue
import sys
import threading
import time
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from fake_acp import Mcp  # noqa: E402

LOCK = threading.Lock()
DEFAULT = [{"lifecycle": "queued"}, {"lifecycle": "started"}, {"init": {}}, {"replay": True},
           {"text": "ok"}, {"result": {}}, {"lifecycle": "completed"}]
SWITCHES = {"-p", "--print", "--verbose", "--replay-user-messages", "--dangerously-skip-permissions",
            "--include-partial-messages", "--strict-mcp-config", "--no-session-persistence", "--no-chrome"}


def beside(*name):
    return os.path.join(HERE, *name)


def log(**entry):
    entry.update(pid=os.getpid(), t=time.time())
    with LOCK, open(beside("claude.log"), "a") as f:
        f.write(json.dumps(entry) + "\n")


def script():
    try:
        with open(beside("claude.json")) as f:
            return json.load(f)
    except FileNotFoundError:
        return {}


def fail(text):
    sys.stderr.write(text + "\n")
    log(exit=1)
    sys.stderr.flush()
    os._exit(1)


def options(argv):
    """{option: value}. A switch maps to True; other options take one value or `--option=value`."""
    out, rest = {}, list(argv)
    while rest:
        name = rest.pop(0)
        name, joined, value = name.partition("=")
        if name == script().get("unsupported"):
            fail(f"error: unknown option '{name}'")
        if not name.startswith("-"):
            continue
        out[name] = value if joined else True if name in SWITCHES or not rest else rest.pop(0)
    return out


class Peer:
    def __init__(self, given):
        self.given = given
        self.resumed = given.get("--resume")
        self.seat = bool(self.resumed or given.get("--session-id"))
        self.session = self.resumed or given.get("--session-id") or str(uuid.uuid4())
        self.answers = {}
        self.mcp = []
        self.servers = []
        self.turn = 0
        self.busy = threading.Lock()
        self.used = {entry["uuid"] for entry in self.history()}
        self.starting = threading.Thread(target=self.tools, daemon=True)

    def path(self):
        return beside("sessions", self.session + ".json")

    def history(self):
        try:
            with open(self.path()) as f:
                return json.load(f)
        except FileNotFoundError:
            return []

    def send(self, frame):
        with LOCK:
            sys.stdout.write(json.dumps(frame) + "\n")
            sys.stdout.flush()

    def emit(self, frame):
        self.send({"session_id": self.session, "uuid": str(uuid.uuid4()), **frame})

    def tools(self):
        config = self.given.get("--mcp-config")
        if not config or script().get("mcp") is False:
            return
        try:
            if not config.lstrip().startswith("{"):
                with open(config) as f:
                    config = f.read()
            for name, spec in json.loads(config)["mcpServers"].items():
                env = [{"name": key, "value": value} for key, value in spec.get("env", {}).items()]
                self.mcp.append(Mcp({**spec, "env": env}))
                self.servers.append(name)
            log(tools=self.servers)
        except Exception as error:  # noqa: BLE001
            log(mcp_error=repr(error))

    def result(self, **fields):
        self.emit({"type": "result", "subtype": "success", "is_error": False, "num_turns": 1,
                   "result": "ok", "permission_denials": [], **fields})

    def opening(self):
        if self.resumed and not self.history():
            reason = f"No conversation found with session ID: {self.session}"
            self.result(subtype="error_during_execution", is_error=True, num_turns=0, errors=[reason])
            fail(reason)
        if self.given.get("--session-id") and self.history():
            fail(f"Error: Session ID {self.session} is already in use.")
        self.starting.start()

    def control(self, frame):
        request = frame["request"]
        mode = script().get("initialize") if self.seat else None
        if request.get("subtype") == "initialize":
            if mode == "silent":
                return
            if mode != "error":
                rows = [{"value": model, "resolvedModel": model, "displayName": model, "description": model,
                         "supportsEffort": True, "supportedEffortLevels": ["low", "medium", "high"]}
                        for model in script().get("models", ["m1"])]
                self.send({"type": "control_response", "response": {
                    "subtype": "success", "request_id": frame["request_id"],
                    "response": {"commands": [], "agents": [], "output_style": "default", "models": rows}}})
                return
        self.send({"type": "control_response", "response": {
            "subtype": "error", "request_id": frame["request_id"], "error": "scripted control refusal"}})

    def ask(self, body):
        key = str(uuid.uuid4())
        self.answers[key] = queue.Queue()
        self.send({"type": "control_request", "request_id": key, "request": body})
        answer = self.answers[key].get()
        self.send(answer)  # the real one echoes the answer it took

    def prompt(self, frame):
        if self.busy.locked():
            log(overlap=frame.get("uuid"))
        with self.busy:
            mine = frame.get("uuid")
            if mine in self.used:
                log(duplicate=mine)
                self.emit({"type": "command_lifecycle", "command_uuid": mine, "state": "completed"})
                self.send({**frame, "session_id": self.session, "isReplay": True})
                return
            self.used.add(mine)
            os.makedirs(beside("sessions"), exist_ok=True)
            history = self.history() + [{"uuid": mine, "message": frame["message"]}]
            with open(self.path(), "w") as f:
                json.dump(history, f)
            turns = script().get("turns") or [DEFAULT]
            steps = turns[min(self.turn, len(turns) - 1)]
            self.turn += 1
            for step in steps:
                (kind, value), = step.items()
                self.play(kind, value, frame, mine)
            log(done=mine)

    def play(self, kind, value, frame, mine):
        if kind in ("lifecycle", "stranger"):
            target = mine if kind == "lifecycle" else str(uuid.uuid4())
            self.emit({"type": "command_lifecycle", "command_uuid": target, "state": value})
        elif kind == "init":
            self.starting.join()
            servers = [{"name": name, "status": "connected"} for name in self.servers]
            self.emit({"type": "system", "subtype": "init", "cwd": os.getcwd(), "tools": [],
                       "mcp_servers": servers, "model": self.given.get("--model"),
                       "permissionMode": self.given.get("--permission-mode", "default"), **value})
        elif kind == "replay":
            self.send({**frame, "session_id": self.session, "isReplay": True})
        elif kind == "text":
            self.emit({"type": "assistant", "parent_tool_use_id": None, "message": {
                "role": "assistant", "model": self.given.get("--model"),
                "content": [{"type": "text", "text": value}]}})
        elif kind == "frame":
            self.emit(value)
        elif kind == "request":
            self.ask(value)
        elif kind == "tool":
            self.starting.join()
            server = next(s for s in self.mcp if value["name"] in s.tools)
            log(tool=server.call("tools/call", value))
        elif kind == "wait":
            while not os.path.exists(beside(value)):
                time.sleep(0.02)
        elif kind == "result":
            self.result(**value)
        else:
            raise ValueError(f"unknown step {kind}")

    def serve(self):
        self.opening()
        for line in sys.stdin:
            if not line.strip():
                continue
            frame = json.loads(line)
            log(**{"in": frame})
            if frame["type"] == "control_request":
                self.control(frame)
            elif frame["type"] == "control_response":
                waiting = self.answers.pop(frame["response"]["request_id"], None)
                if waiting:
                    waiting.put(frame)
            elif frame["type"] == "user":
                threading.Thread(target=self.prompt, args=(frame,), daemon=True).start()
        while self.seat and script().get("ignore_eof"):
            time.sleep(0.1)
        for server in self.mcp:
            server.child.stdin.close()


def main():
    argv = sys.argv[1:]
    log(argv=argv, cwd=os.getcwd(), env_keys=sorted(os.environ))
    if "--version" in argv or "-v" in argv:
        print(f"{script().get('version', '2.1.353')} (Claude Code)")
        return
    given = options(argv)
    if given.get("--input-format") != "stream-json" or given.get("--output-format") != "stream-json":
        fail("fixture: an interactive Claude was started")
    Peer(given).serve()
    log(exit=0)
    sys.stdout.flush()
    os._exit(0)


if __name__ == "__main__":
    main()
