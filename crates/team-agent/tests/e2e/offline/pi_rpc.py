"""Pi 1.8.0 RPC matrix. Imported only by the preflighted sandbox driver."""
import errno
import fcntl
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import socket
import stat
import subprocess
import sys
import threading
import time

from core import require
from pi import cold_send, command, prepare, roster, send, start
from wire import Reply

ARGS = ["--offline", "--no-skills", "--mode", "rpc"]
RELAY = "TEAM_AGENT_PI_RPC_RELAY=1 "  # an RPC worker runs directly in tmux unless its first start asks for a relay
MCP = ["mcp__team_orchestrator__" + name for name in ("send_message", "report_result", "get_team_status")]


def spawn(c, *args):
    return subprocess.Popen(["team-agent", *args], cwd=c.work, env=c.env, stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def frame(data):
    return json.dumps(data, ensure_ascii=False).encode("utf8") + b"\r\n"


class Client:
    """No line splitting other than LF. Consume events while the controller is busy elsewhere."""
    def __init__(self, c, seat=None):
        self.c = c
        self.argv = ["pi-rpc", "attach", seat, "--team", "current"] if seat else ["pi", "--", "--mode", "rpc"]
        self.p = spawn(c, *self.argv)
        self.expected, self.responses, self.order = {}, {}, []
        self.updates, self.events = [], []
        self.reading = threading.Event()
        self.reading.set()
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()

    def _read(self):
        try:
            for line in self.p.stdout:
                self.reading.wait()
                require(line.endswith(b"\n"), "torn stdout")
                data = json.loads(line.decode("utf8"))
                kind, key = data["type"], data.get("id")
                if kind == "response":
                    require(key in self.expected and self.expected.pop(key) == data["command"]
                            and (key is not None or "id" not in data), "stray or misrouted command response")
                    self.order.append(key)
                    self.responses[key] = data
                else:
                    require(kind.startswith(("agent_", "turn_", "message_", "tool_execution_", "extension_ui_",
                                             "auto_", "session_", "queue_", "bash_execution_"))
                            and "rid" not in data and "op" not in data, "non-native stdout")
                    if kind == "bash_execution_update":
                        self.updates.append(key)
                    self.events.append(kind)
        except Exception as exc:
            self.c.wire.error = exc

    def put(self, kind, key, **args):
        data = dict(type=kind, **args)
        if key is not None:
            data["id"] = key
        self.expected[key] = kind
        self.p.stdin.write(frame(data))
        self.p.stdin.flush()

    def answer(self, key, ok=True):
        def check():
            if key not in self.responses and self.p.poll() is not None:
                reason = "RPC frontend exited before response: " + str(self.p.returncode)
                if b"--mode" in self.p.stderr.read(4096):
                    reason += " (--mode rejected)"
                raise RuntimeError(reason)
            return self.responses.get(key)
        data = self.c.wait(check, "missing RPC response: " + str(key))
        require(data["success"] == ok, "unexpected response: " + data["command"])
        return self.responses.pop(key).get("data", {})

    def request(self, kind, **args):
        key = "client-" + str(len(self.order))
        self.put(kind, key, **args)
        return self.answer(key)

    def prompt(self, text):
        require(self.request("prompt", message=text)["disposition"] == "started", "frontend not idle")

    def idle(self):
        def settled():
            state = self.request("get_state")
            return state if not (state["isStreaming"] or state["isCompacting"] or state["pendingMessageCount"]) else None
        return self.c.wait(settled, "Pi did not settle")

    def close(self, slow=False):
        self.reading.set()
        try:
            self.p.stdin.close()
        except BrokenPipeError:
            require(slow, "broken frontend")
        code = self.p.wait(timeout=8)
        self.reader.join(3)
        require(not self.reader.is_alive() and (slow or (code == 0 and not self.expected)), "unclean frontend EOF")
        self.c.wire.check()


def inspect_seat(c, name, rpc):
    state = roster(c)
    row = state["leader_receiver"] if name == "leader" else state["agents"][name]
    endpoint = Path(row.get("tmux_socket") or row.get("native_endpoint") or state["tmux_socket"])
    pane = row["pane_id"]
    pid = int(c.tmux("display-message", "-p", "-t", pane, "#{pane_pid}", endpoint=endpoint))
    require(pid == int(row.get("pane_pid", pid)), "wrong carrier process")
    identity = dict(endpoint=endpoint, pane=pane, pid=pid)
    if not rpc:
        require(not row.get("pi_rpc"), "TUI inadvertently switched to RPC")
        return identity
    mark = row["pi_rpc"]
    path = Path(mark["socket"])
    require(mark["v"] == 1 and mark["generation"] and path.is_absolute() and len(bytes(path)) < 104
            and c.root in path.resolve().parents and path.is_socket() and not path.is_symlink()
            and path.stat().st_uid == os.geteuid() and stat.S_IMODE(path.stat().st_mode) == 0o600
            and stat.S_IMODE(path.parent.stat().st_mode) == 0o700, "unsafe RPC endpoint")
    require(not row.get("pi_editor_generation"), "RPC also published editor channel")
    if name == "echo":
        require(row["provider"] == "pi" and row["cli_args"] == ARGS, "lost ordered worker settings")
    else:
        require(row["leader_session_uuid"] and row["owner_epoch"] and row["binding_nonce"], "unbound leader")
    # Only inspect command lines in this fixture's exact carrier subtree.
    parents = {int(p): int(parent) for p, parent in (line.split() for line in
               c.call("ps", "-axo", "pid=,ppid=").splitlines())}

    def children(p):
        return [k for k, v in parents.items() if v == p]

    def argv(p):
        return c.call("ps", "-ww", "-p", str(p), "-o", "command=", check=False)

    tree = [pid]
    for owner in tree:
        tree.extend(children(owner))
    relay, = [p for p in tree if "__pi-rpc-relay" in argv(p).split()[:3]]
    # A busy relay may also have transient helpers. Only Pi owns the team MCP server.
    pairs = [(child, server) for child in children(relay) for server in children(child)
             if "mcp-server" in argv(server).split()[:3]]
    require(len(pairs) == 1, "expected one relay -> Pi -> MCP server chain")
    native, server = pairs[0]
    raw = argv(relay)
    require("--mode rpc" in raw and " -- pi " in raw and (name != "echo" or " ".join(ARGS) in raw),
            "relay did not launch the expected Pi argument vector")
    return dict(identity, generation=mark["generation"], socket=path, relay=relay, native=native, server=server)


def exited(c, seat, include_carrier=True):
    keys = ("relay", "native", "server") + (("pid",) if include_carrier else ())
    pids = [str(seat[k]) for k in keys if k in seat]
    witness = str(os.getpid())
    remaining = c.call("ps", "-p", ",".join([witness, *pids]), "-o", "pid=")
    return remaining == witness and ("socket" not in seat or not seat["socket"].exists())


def audit(c):
    # Passthrough only. Record operation, endpoint and target, never arguments or pane contents.
    real = shutil.which("tmux", path=c.env["PATH"])
    require(real, "tmux not found")
    log = c.root / "op"
    wrapper = c.root / "bin/tmux"
    wrapper.write_text("""#!/bin/sh
op=; sock=; pane=; prev=
for arg do
  case "$prev" in -S|-L) sock=$arg;; -t) pane=$arg;; esac
  case "$arg" in send-keys|send|paste-buffer|pasteb|capture-pane|capturep|list-panes|display-message) op=$arg;; esac
  prev=$arg
done
if test -n "$op"; then printf '%s\\t%s\\t%s\\n' "$op" "$sock" "$pane" >> """ + shlex.quote(str(log)) + """
fi
exec """ + shlex.quote(real) + """ "$@"
""")
    wrapper.chmod(0o700)

    def check(seats, all_rpc):
        lines = [line.split("\t") for line in log.read_text().splitlines()]
        require(any(op == "list-panes" for op, _, _ in lines), "no tmux audit control")
        for op, endpoint, target in lines:
            if op in ("display-message", "list-panes"):
                continue
            require(not all_rpc and not any(str(s["endpoint"]) == endpoint and
                    (not target or target.endswith(s["pane"])) for s in seats), "RPC business used tmux")
        c.report["business_keys"] = 0
    return check


def delivered(row, rpc, status="sent"):
    require(row["ok"] and row["status"] == status and row["stored"] and row["live"]
            and not row.get("duplicate") and row["message_id"], "delivery did not commit")
    if rpc:
        require(row["delivery"] == "native" and row["route"] == "pi_rpc" and row["accepted"]
                and row["submission"] == "accepted" and row["disposition"] in ("started", "queued"),
                "missing native prompt acceptance")
    else:
        require(row["delivery"] == "physical", "non-RPC path changed")


def users(messages):
    return [m["content"] if isinstance(m["content"], str) else
            "".join(block["text"] for block in m["content"] if block["type"] == "text")
            for m in messages if m.get("role") == "user"]


def inbox(c, name):
    return json.loads(c.call(*command("inbox", name, "-n", "100")))["messages"]


def leaders(c):
    return json.loads(c.call("team-agent", "leaders", "--workspace", str(c.work), "--json"))["leaders"]


def team_send(c, address, text, *options):
    return json.loads(c.call("team-agent", "send", "--detail", "--json", *options, address, text, check=False))


def identity(state):
    return state["sessionId"], state["sessionFile"]


def native_users(c, state):
    session, filename = identity(state)
    path = Path(filename).resolve()
    require(c.root / "pi" in path.parents, "foreign transcript")
    with path.open("rb") as stream:
        head = json.loads(next(stream))
        require(head["id"] == session and head["type"] == "session" and Path(head["cwd"]).resolve() == c.work,
                "wrong native header")
        return users([entry["message"] for entry in map(json.loads, stream) if entry["type"] == "message"])


class Team:
    def __init__(self, c):
        self.c = c
        self.parent = c.scenario not in ("tui-leader", "tui-both")
        self.worker = c.scenario not in ("tui-worker", "tui-both")
        self.role = "ROLE" + c.token
        self.launch = "BOOT" + c.token
        self.calls, self.seen, self.receipts = {}, {}, {}
        self.busy = c.scenario == "busy"
        self.held, self.release, self.queued = threading.Event(), threading.Event(), threading.Event()
        self.waiting = threading.Event()
        self.delay = int(c.scenario.split("-")[1]) if c.scenario.startswith("cold-") else None
        self.register("start", self.start_command())
        c.report.update(campaign=c.token, queued=[], rpc_seats=int(self.parent) + int(self.worker))
        c.wire.script = self.script

    def task(self, i):
        return f"TASK{i}{self.c.token}"

    def answer(self, i):
        return f"ANSWER{i}{self.c.token}"

    def register(self, step, line):
        marker = self.launch if step == "start" else "CONTROL_" + step + self.c.token
        self.calls[marker] = Reply(tool="bash", args={"command": line}, call_id=step)
        return marker

    def start_command(self):
        name = self.c.scenario
        if self.delay is not None:
            return RELAY + shlex.join([sys.executable, "-BsES", __file__, str(self.delay), self.role, self.task(1)])
        line = ""
        args = start(self.role)
        if name in ("instant", "tui-leader", "tui-worker"):
            # It is the real leader's bash tool that creates the external declaration.
            extra = ["--offline"] if name == "instant" else ARGS
            self.source = ("---\nprovider: pi\nmodel: m35/m35-chat\nbypass: false\ncli_args:\n" +
                           "".join("  - " + arg + "\n" for arg in extra) + "---\n" + self.role + "\n")
            line = "printf %s " + shlex.quote(self.source) + " > ../echo.md && "
            args = command("agent", "add", "echo", "--role-file", "../echo.md")
            if name != "tui-leader":
                args.append("--cli-args=" + json.dumps(ARGS if self.worker else []))
        elif self.worker:
            args.extend(["--cli-args", json.dumps(ARGS)])
        return line + (RELAY if self.worker else "") + shlex.join(args) + " > ../start.json"

    def once(self, step, request):
        require(step not in self.seen, "duplicate model step: " + step)
        self.seen[step] = request

    def receipt(self, step):
        return json.loads((self.c.root / (step + ".json")).read_text())

    def check_send(self, step, receipt, rpc):
        require(receipt["recipient"] == ("echo" if step.startswith("send") else "leader"), "wrong recipient")
        delivered(receipt, rpc, "reported" if step == "report" else "sent")
        self.receipts[step] = receipt

    def script(self, request):
        c, b = self.c, request["body"]
        messages = b["messages"]
        names = [t["function"]["name"] for t in b["tools"]]
        system = " ".join(str(m["content"]) for m in messages if m["role"] == "system")
        require(request["path"] == "/v1/chat/completions" and b["model"] == "m35-chat"
                and "Team Agent" in system and "send_message" in system and "bash" in names
                and all(names.count(t) == 1 for t in MCP), "invalid model, prompt or advertised tools")
        worker = self.role in system
        turns = users(messages)
        require(self.role not in str(turns), "role text leaked to users")
        last = messages[-1]
        # A busy follow-up can arrive on the same POST as the preceding tool result.
        result = messages[-2] if last["role"] == "user" else last
        if result["role"] == "tool":
            step = result["tool_call_id"]
            self.once("result:" + step, request)
            if step.startswith("reply") or step == "report":
                require(worker, "tool result under wrong role")
                self.check_send(step, json.loads(result["content"]), self.parent)
                if step == "reply1" and self.busy:
                    require(self.receipts[step]["disposition"] == "queued" and
                            "sent_ns" not in self.seen["result:send2"], "leader was not busy")
                    c.report["queued"].append("leader")
                    self.queued.set()
                if step == "reply1" and c.scenario == "instant":
                    return Reply(tool=MCP[1], args={"summary": "REPORT" + c.token, "status": "done",
                                 "presentation": {"sink": "leader", "class": "message"}}, call_id="report",
                                 hold=self.waiting)
            else:
                require(not worker, "leader command executed by worker")
                row = self.receipt(step)
                if step == "start":
                    require(row["ok"] and row["steps"][0]["ok"] and row["steps"][0]["leader_bind_ok"],
                            "leader did not start and bind its worker")
                    if self.delay is not None:
                        ms = int((c.root / "delay.json").read_text()) / 1e6
                        c.report["start_to_send_ms"] = ms
                        require(self.delay <= ms < self.delay + 25, "missed cold interval")
                        self.check_send("send1", self.receipt("send1"), True)
                    else:
                        return self.send_tool(1)
                elif step.startswith("send"):
                    self.check_send(step, row, self.worker)
                    if self.busy and step == "send1":
                        return self.send_tool(2, self.held)
                    if self.busy and step == "send2":
                        require(row["disposition"] == "queued" and self.held.is_set()
                                and "sent_ns" not in self.seen["worker1"], "worker was not busy")
                        c.report["queued"].append("echo")
                        self.release.set()
                        return Reply(text="QUEUED", hold=self.queued)
                elif step == "stop":
                    require(row["ok"], "leader stop failed")
                    return Reply(text="STOPPED")
                elif step.startswith("refuse"):
                    require(not row["ok"], "invalid lifecycle change succeeded")
                else:
                    require(step.startswith("restart") and row["ok"], "restart failed")
        if last["role"] != "user":
            require(last["role"] == "tool", "unexpected model role")
            return Reply(text="ACK")
        text = turns[-1]
        if not worker and text in self.calls:
            tool = self.calls[text]
            self.once("call:" + tool.call_id, request)
            return tool
        for i in range(1, 4):
            if worker and text == "Team Agent message from leader:\n\n" + self.task(i):
                self.once("worker" + str(i), request)
                require(turns == ["Team Agent message from leader:\n\n" + self.task(j) for j in range(1, i+1)],
                        "lost or duplicated worker input")
                pause = self.busy and i == 1
                if pause:
                    self.held.set()
                return Reply(tool=MCP[0], args={"to": "leader", "content": self.answer(i)},
                             call_id=f"reply{i}", hold=self.release if pause else None)
            if not worker and text == "Team Agent message from echo:\n\n" + self.answer(i):
                self.once("leader" + str(i), request)
                require(turns[0] == self.launch and turns.count(text) == 1, "different leader conversation")
                if not self.parent:
                    return Reply(tool="bash", args={"command": shlex.join(command("stop")) + " > ../stop.json"},
                                 call_id="stop", hold=self.release)
                return Reply(text="RECEIVED")
        if not worker and text == "Team Agent result from echo:\n\nREPORT" + c.token:
            self.once("reported", request)
            return Reply(text="REPORTED")
        if c.token in text and c.scenario in ("reconnect", "faults"):
            require("FAIL_" not in text, "unverified binding received a prompt")
            return Reply(text="OBSERVED")
        raise RuntimeError("unexpected Pi user message")

    def send_tool(self, i, hold=None):
        step = f"send{i}"
        return Reply(tool="bash", args={"command": shlex.join(send(self.task(i))) + f" > ../{step}.json"},
                     call_id=step, hold=hold)

    def exchange(self, i):
        c = self.c
        self.wait("leader" + str(i))
        c.wait(lambda: f"reply{i}" in self.receipts and f"send{i}" in self.receipts, "missing tool confirmation")
        for name, sender, step, marker in (("echo", "leader", "send", self.task(i)),
                                            ("leader", "echo", "reply", self.answer(i))):
            match, = [m for m in inbox(c, name) if m["content"] == marker]
            require(match["sender"] == sender and match["recipient"] == name
                    and match["message_id"] == self.receipts[step + str(i)]["message_id"], "inbox identity mismatch")
        c.report.update(tools_verified=True, round_trips=i)

    def wait(self, step):
        return self.c.wait(lambda: self.seen.get(step), "missing Pi model step: " + step, 45)

    def action(self, front, step, args):
        front.idle()
        marker = self.register(step, shlex.join(args) + f" > ../{step}.json")
        front.prompt(marker)
        self.wait("result:" + step)
        front.idle()

    def boot(self):
        c = self.c
        if self.parent:
            self.front = Client(c)
            self.front.prompt(self.launch)
        else:
            c.tmux("new-session", "-d", "-x", "154", "-y", "42", "-s", "leader",
                   "team-agent", "pi", "--", "--model", "m35/m35-chat")
            c.wait(lambda: "• leader" in self.screen(), "TUI leader prompt")
            c.tmux("send-keys", "-t", "leader", "-l", self.launch)
            time.sleep(0.25)
            c.tmux("send-keys", "-t", "leader", "Enter")

    def screen(self):
        return self.c.tmux("capture-pane", "-p", "-t", "leader", check=False)


def check_history(client, expected):
    def complete():
        messages = users(client.request("get_messages")["messages"])
        return messages if all(any(text in x for x in messages) for text in expected) else None
    messages = client.c.wait(complete, "incomplete Pi history")
    state = client.idle()
    disk = native_users(client.c, state)
    model = [users(request["body"]["messages"])[-1] for request in client.c.wire.records
             if request["body"]["messages"][-1]["role"] == "user"]
    for history in (disk, messages, model):
        positions = []
        for text in expected:
            index, = [i for i, x in enumerate(history) if text in x]
            positions.append(index)
        require(positions == sorted(set(positions)), "reordered or repeated Pi input")
    return state


def check_observation(c):
    listing, = leaders(c)
    qualified = str(c.work) + "::current/leader"
    require(qualified in listing["send_hint"] and listing["team_key"] == "current", "qualified leader absent")
    for args in (("status", "echo"), ("status", "echo", "--detail")):
        status = json.loads(c.call(*command(*args)))
        row, = status["nodes"]
        require(row["runtime_status"] == "running" and "pi-rpc attach" in str(status), "unproven RPC status")
    locate = json.loads(c.call(*command("locate")))
    require("pi-rpc attach" in str(locate) and "echo" in str(locate["endpoints"]), "missing RPC route")
    doctor = json.loads(c.call(*command("doctor")))
    require(doctor["ok"], "doctor degraded for active RPC pair")
    return qualified


def reconnect(c, client, name, old_seat, target):
    previous = identity(client.idle())
    other = spawn(c, "pi-rpc", "attach", name, "--team", "current")
    stdout, stderr = other.communicate(frame({"type": "get_state"}), timeout=8)
    require(other.returncode and not stdout and b"occupied" in stderr.lower(), "multiple writable frontends")
    for op in ("new_session", "switch_session", "fork", "clone"):
        client.put(op, op)
        client.answer(op, ok=False)
    client.put("get_state", None)
    require(identity(client.answer(None)) == previous, "session switch or anonymous response drift")
    client.put("bash", "slow", command="sleep 0.6; printf rpc")
    client.put("get_state", "fast")
    require(identity(client.answer("fast")) == previous, "wrong response ID")
    require("rpc" in client.answer("slow")["output"] and client.order.index("fast") < client.order.index("slow")
            and client.updates and set(client.updates) == {"slow"}, "out-of-order bash attribution")

    long = name + c.token + "\n" + "中文测试\u2028不是换行\u2029" * 900
    prefix = "HALF_" + name + c.token
    data = frame(dict(type="prompt", id="split", message=long, streamingBehavior="followUp"))
    cut = data.index("中".encode()) + 1  # deliberately inside a UTF-8 scalar
    client.expected["split"] = "prompt"
    client.p.stdin.write(data[:cut])
    client.p.stdin.flush()
    ref = ["--message-id", "split-" + name]
    first = team_send(c, target, prefix, *ref)
    delivered(first, True)
    duplicate = team_send(c, target, prefix, *ref)
    require(duplicate["duplicate"] and not duplicate["live"] and duplicate["record_ref"] == first["record_ref"],
            "previous acceptance was counted as another live delivery")
    client.p.stdin.write(data[cut:])
    client.p.stdin.flush()
    require(client.answer("split")["disposition"] in ("started", "queued"), "split frame rejected")
    check_history(client, [prefix, long])
    # Stop draining. A large history fills the frontend pipe even if the relay's
    # own byte budget is larger. Neither path may stall a team submission.
    client.reading.clear()
    for i in range(64):
        client.put("get_messages", f"backpressure{i}")
    slow = "SLOW_" + name + c.token
    delivered(team_send(c, target, slow), True)
    client.close(slow=True)
    detached = "DETACHED_" + name + c.token
    if name == "leader":
        delivered(team_send(c, "current", detached, "--to-leader"), True)
    else:
        delivered(team_send(c, target, detached), True)
    fresh = Client(c, name)
    state = check_history(fresh, [prefix, long, slow, detached])
    require(identity(state) == previous and inspect_seat(c, name, True) == old_seat, "reattach changed owner")
    c.report.setdefault("frame_checks", []).append(name)
    return fresh


def preserve(team, old):
    c = team.c
    child = Client(c, "echo")
    before = check_history(child, [team.task(1)])
    exact = identity(before)
    child.close()
    path = Path(exact[1])
    c.report["generations"] = [old["generation"]]
    args = command("agent", "restart", "echo", "--session", "preserve")
    parent_session = identity(team.front.idle())
    parent_owner = roster(c)["leader_receiver"]["leader_session_uuid"]
    row = roster(c)["agents"]["echo"]
    require((row["session_id"], row["rollout_path"]) == exact, "restart lacks real worker session")
    missing = c.root / "aside"
    path.rename(missing)
    try:
        team.action(team.front, "refuseMissing", args)
        require(not path.exists() and inspect_seat(c, "echo", True) == old, "missing session tore down old worker")
    finally:
        missing.rename(path)
    c.report["missing_history_refused"] = True
    team.action(team.front, "refuseDrift", [*start(team.role), "--cli-args=[]"])
    require(inspect_seat(c, "echo", True) == old, "live argument drift destroyed old seat")
    for i, cmd in enumerate((args, command("restart", "--session", "preserve")), 2):
        team.action(team.front, f"restart{i}", cmd)
        current = inspect_seat(c, "echo", True)
        c.wait(lambda: exited(c, old), "old relay generation still alive")
        require(all(current[k] != old[k] for k in ("native", "pid", "relay", "server", "generation", "socket")),
                "stale generation survived preserve")
        require(identity(team.front.idle()) == parent_session and
                roster(c)["leader_receiver"]["leader_session_uuid"] == parent_owner,
                "restart broke the original leader binding")
        c.report["generations"].append(current["generation"])
        argv = c.call("ps", "-ww", "-p", str(current["relay"]), "-o", "command=")
        require("--session " + str(path) in argv and "--session-id " not in argv, "non-exact resume")
        child = Client(c, "echo")
        require(identity(child.idle()) == exact, "pre-send session drift")
        team.action(team.front, f"send{i}", send(team.task(i)))
        team.exchange(i)
        after = check_history(child, [team.task(j) for j in range(1, i + 1)])
        row = roster(c)["agents"]["echo"]
        require(identity(after) == exact == (row["session_id"], row["rollout_path"]), "replacement lost history")
        child.close()
        old = current
    return old


def faults(team, seat):
    c = team.c
    file = c.work / ".team/runtime/state.json"
    c.report["refused"] = []
    bare = team_send(c, "echo", "FAIL_BARE_" + c.token, "--bare")
    require(not bare["ok"] and not bare.get("stored") and len(inbox(c, "echo")) == 1, "bare reached inbox")
    # Perturb only this fresh fixture's published state. Restore the field, not
    # the old file, so any product-side observation or submission stays visible.
    def patch(parts, value):
        with (file.parent / "state-save.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            state = json.loads(file.read_text())
            node = state["teams"]["current"]
            for part in parts[:-1]:
                node = node[part]
            previous, node[parts[-1]] = node[parts[-1]], value
            tmp = file.with_suffix(".fault")
            tmp.write_text(json.dumps(state))
            tmp.replace(file)
            return previous

    for name, path, wrong in (
            ("endpoint", ["agents", "echo", "pi_rpc", "socket"], str(c.root / "absent")),
            ("birth", ["agents", "echo", "pane_birth_identity"], "macos:1:1"),
            ("generation", ["agents", "echo", "pi_rpc", "generation"], "stale-" + c.token),
            ("owner_epoch", ["leader_receiver", "owner_epoch"], 987654321)):
        prior = patch(path, wrong)
        try:
            if name == "owner_epoch":
                require(not leaders(c), "old owner still discoverable")
            receipt = team_send(c, "leader" if name == "owner_epoch" else "echo", "FAIL_" + name + c.token)
            require(not receipt.get("live") and not receipt.get("accepted"), "stale binding delivered")
            if name == "endpoint":
                require(receipt["stored"] and receipt["submission"] == "not_attempted", "lost offline input")
            c.report["refused"].append(name)
        finally:
            patch(path, prior)

    # Suspend only the verified Pi child; its relay must retain written-but-
    # unconfirmed input and must never retry it on reconnect or the same ID.
    require(inspect_seat(c, "echo", True) == seat, "ownership changed before suspend")
    marker = "HELD_" + c.token
    os.kill(seat["native"], signal.SIGSTOP)
    try:
        first = team_send(c, "echo", marker, "--message-id", "held")
        require(first["stored"] and not first["live"] and first["submission"] == "uncertain",
                "no uncertainty after lost acknowledgment")
        again = team_send(c, "echo", marker, "--message-id", "held")
        require(again["duplicate"] and not again["live"] and again["record_ref"] == first["record_ref"],
                "same ID replayed instead of observing original record")
        c.report["same_ref"] = True
    finally:
        require(c.call("ps", "-o", "ppid=", "-p", str(seat["native"])) == str(seat["relay"]),
                "Pi changed parent while suspended")
        os.kill(seat["native"], signal.SIGCONT)
    client = Client(c, "echo")
    state = check_history(client, [team.task(1), marker])
    client.close()
    require(not any("FAIL_" in x for x in native_users(c, state) + native_users(c, team.front.idle())),
            "stale input reappeared")
    require(sum(m["content"] == marker for m in inbox(c, "echo")) == 1, "duplicate durable record")
    c.report["uncertain_once"] = True


def cursor_wait(team):
    """A program waits at the tail of the leader inbox while the worker's real report_result lands."""
    c = team.c
    before = json.loads(c.call(*command("inbox", "leader", "--after", "0", "-n", "100")))
    require(before["messages"][-1]["content"] == team.answer(1)
            and re.fullmatch("ic1_[0-9a-f]{32}", before["cursor"]), "wrong inbox tail or cursor")
    reader = spawn(c, *command("inbox", "leader", "--after", before["cursor"], "--wait", "40")[1:])
    try:
        time.sleep(1)
        require(reader.poll() is None, "cursor reader did not wait")
        team.waiting.set()
        stdout, stderr = reader.communicate(timeout=45)
    finally:
        team.waiting.set()
        if reader.poll() is None:
            reader.kill()
            reader.communicate()
    require(reader.returncode == 0 and not stderr, "cursor reader failed")
    page = json.loads(stdout)
    row, = page["messages"]
    c.wait(lambda: "report" in team.receipts, "missing report_result response")
    require(row["message_id"] == team.receipts["report"]["message_id"] and row["kind"] == "result"
            and row["sender"] == "echo" and row["content"] == "REPORT" + c.token
            and page["cursor"] == row.pop("cursor") != before["cursor"], "reader got another record")
    # Exactly what default mode shows, and every business field exactly as stored.
    shown, = [m for m in inbox(c, "leader") if m["message_id"] == row["message_id"]]
    frames = [json.loads(line) for path in (c.work / ".team/inbox/current/leader").glob("*.jsonl")
              for line in path.read_bytes().splitlines()]
    stored, = [f["data"] for f in frames if f["data"]["message_id"] == row["message_id"]]
    internal = {"submission_tracking", "request_id", "provenance"}
    require(row == shown and all(row.get(k) == v for k, v in stored.items() if k not in internal),
            "reader changed the stored result")
    c.report["cursor_wait"] = True


def stop(team, leader, worker):
    c = team.c
    if team.parent:
        previous = identity(team.front.idle())
        team.action(team.front, "stop", command("stop"))
    else:
        team.release.set()
        c.wait(lambda: "STOPPED" in team.screen(), "leader stop confirmation")
    action, = team.receipt("stop")["steps"]
    require(action["ok"] and action["session_closed"] and not action["probe_degraded"]
            and not action["verification_degraded"] and action["residuals"] ==
            {"owned_files": [], "processes": [], "sessions": []}, "partial stop")
    c.wait(lambda: exited(c, worker), "worker tree or private socket survived stop")
    panes = c.tmux("list-panes", "-a", "-F", "#{pane_id}", endpoint=worker["endpoint"], check=False)
    require(worker["pane"] not in panes.splitlines(), "worker pane survived stop")
    c.report["stop_verified"] = True
    if team.parent:
        team.front.close()
        after = Client(c, "leader")
        require(identity(check_history(after, [team.launch, team.answer(1)])) == previous,
                "team stop broke leader reattachment")
        after.close()
        c.report["leader_resumed"] = True
        endpoint, pane = leader["endpoint"], leader["pane"]

        def exit_status():
            return c.tmux("display-message", "-p", "-t", pane,
                          "#{@team-agent-provider-exit-status}", endpoint=endpoint, check=False)
        require(exit_status() == "running", "leader supervision did not report running")
        require(c.call("ps", "-o", "ppid=", "-p", str(leader["native"])) == str(leader["relay"]),
                "leader Pi no longer belongs to this relay")
        os.kill(leader["native"], signal.SIGTERM)
        code = c.wait(lambda: (value := exit_status()).isdecimal() and value,
                      "missing numeric provider exit receipt")
        require(code == str(128 + signal.SIGTERM), "wrong Pi exit receipt after direct SIGTERM")
        c.report["provider_exit"] = int(code)
        c.wait(lambda: exited(c, leader, False) and not leaders(c), "leader still published or running")
        # The documented inert supervision shell remains until its host closes.
        c.tmux("kill-pane", "-t", pane, endpoint=endpoint)
        c.wait(lambda: exited(c, leader), "host is still live")
    else:
        c.tmux("send-keys", "-t", "leader", "C-d")

    def stopped():
        for path in (c.socket, leader["endpoint"], worker["endpoint"]):
            with socket.socket(socket.AF_UNIX) as probe:
                if probe.connect_ex(str(path)) not in (errno.ECONNREFUSED, errno.ENOENT):
                    return False
        return True

    c.wait(stopped, "tmux listener survived host exit")
    require(not any((c.root / "t").glob("team-agent-spawn-*/*")), "temporary spawn file residue")
    for path in (c.root / "t").rglob("*.lock"):
        with path.open() as stream:
            fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
    c.report["host_closed"] = True


def run(c):
    require(c.report["version"] == "1.8.0" and not any(c.work.iterdir()), "not an empty Pi 1.8.0 fixture")
    prepare(c)
    verify_audit = audit(c)
    team = Team(c)
    team.boot()
    team.exchange(1)
    leader = inspect_seat(c, "leader", team.parent)
    worker = inspect_seat(c, "echo", team.worker)
    rpc = [s for s in (leader, worker) if "relay" in s]
    require(len({s["native"] for s in rpc}) == len({s["socket"] for s in rpc}) == len(rpc),
            "shared RPC children or sockets")
    if hasattr(team, "source"):
        require((c.root / "echo.md").read_text() == team.source, "external role was overwritten")
    first = team.seen["worker1"]
    c.report["first_tool_ms"] = (first["sent_ns"] - first["at_ns"]) / 1e6
    if team.busy:
        team.exchange(2)
        require(first["at_ns"] < team.seen["result:send2"]["at_ns"] <= first["sent_ns"]
                <= team.seen["result:reply1"]["at_ns"] <= team.seen["result:send2"]["sent_ns"]
                and first["sent_ns"] < team.seen["worker2"]["at_ns"], "busy overlap unproven")
    if c.scenario == "instant":
        cursor_wait(team)
        team.wait("reported")
        c.wait(lambda: "report" in team.receipts, "missing report_result response")
        record, = [m for m in inbox(c, "leader") if m["content"] == "REPORT" + c.token]
        require(record["sender"] == "echo" and record["kind"] == "result" and
                record["message_id"] == team.receipts["report"]["message_id"], "report_result not durable")
        c.report["reported"] = True
    if team.worker:
        child = Client(c, "echo")
        check_history(child, [team.task(i) for i in range(1, c.report["round_trips"] + 1)])
        child.close()
    if team.parent:
        check_history(team.front, [team.launch, team.answer(1)])
        require("tool_execution_end" in team.front.events, "missing native team tool events")
    if c.scenario == "reconnect":
        target = check_observation(c)
        for name, client, seat, address in (("leader", team.front, leader, target),
                                            ("echo", Client(c, "echo"), worker, "echo")):
            fresh = reconnect(c, client, name, seat, address)
            if name == "leader":
                team.front = fresh
            else:
                fresh.close()
    if c.scenario == "restart":
        worker = preserve(team, worker)
        rpc.append(worker)
    if c.scenario == "faults":
        faults(team, worker)
    stop(team, leader, worker)
    verify_audit(rpc, team.parent and team.worker)


if __name__ == "__main__":
    # Executed ONLY by the real leader's bash tool, within the case sandbox.
    require(Path(__file__).resolve() == Path.cwd().parent / "code/pi_rpc.py", "use run.py --provider pi_rpc")
    cold_send(int(sys.argv[1]), sys.argv[2], sys.argv[3], ["--cli-args", json.dumps(ARGS)])
