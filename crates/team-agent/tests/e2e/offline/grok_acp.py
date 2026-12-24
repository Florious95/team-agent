"""Offline real Grok 2.0.25 ACP worker (M52): one persistent session, no terminal UI.

The operator's pane leads the team and runs every command. The model is the loopback mock, so each
message must become exactly one native turn and, where scripted, one reply through the team tool.
"""
import errno
import json
import os
from pathlib import Path
import shlex
import shutil
import socket
import subprocess
import sys
import threading
import time

from core import checked_base, require
from wire import Reply


NATIVE = "grok"
VERSION = "2.0.25"
LANE = "grok_acp"
BUSY = ("task1", "task2", "task3")


def drive():
    """Runs in the operator's pane, which leads the team: one command per numbered request."""
    number = 0
    while True:
        request = Path(f"q{number}.json")
        while not request.exists():
            time.sleep(0.02)
        proc = subprocess.run(["team-agent", *json.loads(request.read_text()), "--team", "current", "--json"],
                              stdin=subprocess.DEVNULL, capture_output=True, text=True)
        temp = Path("answer.tmp")
        temp.write_text(json.dumps(dict(code=proc.returncode, out=proc.stdout, err=proc.stderr[-800:])))
        temp.rename(f"a{number}.json")
        number += 1


class Rig:
    def __init__(self, c):
        self.c = c
        self.asked = 0
        self.role = "ROLE" + c.token
        self.texts = {name: name.upper() + c.token for name in (*BUSY, "wait")}
        self.calls = {}  # task -> (tool, arguments) the model asks for instead of a plain team reply
        self.hold = {}
        self.turns = c.report["model_turns"] = []
        self.first = {}  # task -> the request that opened its turn
        self.home = c.root / "h/.grok"
        self.home.mkdir()
        self.config = self.home / "config.toml"
        self.config.write_text(f"""[cli]
auto_update = false
[models]
default = "mock"
[model.mock]
model = "mock"
base_url = "{checked_base(c.base, c.port)}/v1"
api_backend = "chat_completions"
env_key = "MOCK_KEY"
context_window = 100000
""")
        self.settings = self.config.read_bytes()
        real = shutil.which("grok", path=c.env["PATH"])
        self.log = c.root / "wrapper.log"
        wrapper = c.root / "bin/grok"
        # The user's own PATH entry: every launch must pass here, and exec keeps its PID.
        wrapper.write_text(f'#!/bin/sh\nprintf "%s|%s\\n" "$$" "$*" >> {shlex.quote(str(self.log))}\n'
                           f'export MOCK_KEY=m35-fixture-only\nexec {shlex.quote(real)} "$@"\n')
        wrapper.chmod(0o555)
        c.wire.models = ("mock",)
        c.wire.script = self.script
        c.tmux("new-session", "-d", "-x", "154", "-y", "42", "-s", "leader", sys.executable, "-BsES", __file__)

    def script(self, request):
        body = request["body"]
        tools = [t["function"]["name"] for t in body.get("tools", [])]
        if len(tools) < 2:  # Grok's own title request, not a turn
            return Reply(text="title")
        messages = body["messages"]
        at, task = max(((i, name) for i, m in enumerate(messages) if m["role"] == "user"
                        for name, text in self.texts.items() if text in json.dumps(m["content"])), default=(-1, None))
        require(task, "a model turn without a team message")
        if any(m["role"] in ("assistant", "tool") for m in messages[at + 1:]):
            return Reply(text="done")
        self.turns.append(task)
        self.first.setdefault(task, json.dumps(messages))
        tool, args = self.calls.get(task) or ("CallMcpTool", dict(
            server="team_orchestrator", toolName="send_message",
            arguments=dict(to="leader", content="REPLY-" + self.texts[task])))
        return Reply(tool=tool, args=args, call_id="call_" + task, hold=self.hold.get(task))

    def cli(self, *args, timeout=60):
        n, self.asked = self.asked, self.asked + 1
        temp = self.c.work / "request.tmp"
        temp.write_text(json.dumps(args))
        temp.rename(self.c.work / f"q{n}.json")
        answer = self.c.work / f"a{n}.json"
        self.c.wait(answer.exists, " ".join(args[:2]) + " did not return", timeout)
        raw = json.loads(answer.read_text())
        return raw["code"], json.loads(raw["out"]) if raw["out"].strip() else {"err": raw["err"]}

    def ok(self, *args):
        code, data = self.cli(*args)
        require(code == 0 and data.get("ok") is True, f"{args[0]} exited {code}: {json.dumps(data)[-700:]}")
        return data

    def start(self, bypass):
        self.ok("start", "echo", "--provider", LANE, "--model", "mock", "--bypass", bypass, "--role", self.role)

    def send(self, task):
        return self.cli("send", "--detail", "echo", self.texts[task])[1]

    def deliver(self, task):
        got = self.send(task)
        want = dict(ok=True, route=LANE, submission="accepted", live=True, delivery="native")
        require({k: got.get(k) for k in want} == want, f"{task} was not accepted: {json.dumps(got)[-700:]}")

    def stored(self, task):
        got = self.send(task)
        require(got.get("stored") is True and got.get("live") is not True and got.get("submission") != "accepted",
                f"{task} was not left waiting: {json.dumps(got)[-700:]}")
        return got

    def inbox(self, who):
        code, data = self.cli("inbox", who, "-n", "50")
        require(code == 0, f"inbox {who} exited {code}")
        return [m["content"] for m in data["messages"]]

    def replied(self, *tasks):
        want = ["REPLY-" + self.texts[t] for t in tasks]
        self.c.wait(lambda: all(w in self.inbox("leader") for w in want), f"no reply to {tasks}", 30)
        got = [m for m in self.inbox("leader") if m.startswith("REPLY-")]
        require(got == want, f"expected one reply each in order for {tasks}, got {len(got)}")

    def idle(self):
        """A finished turn: the relay takes the next message only then."""
        time.sleep(1.5)

    def launches(self):
        rows = [row.split("|", 1) for row in self.log.read_text().splitlines()]
        return [(int(pid), argv) for pid, argv in rows if argv.endswith(" stdio")]

    def session(self):
        state = json.loads((self.c.work / ".team/runtime/state.json").read_text())
        return state["teams"]["current"]["agents"]["echo"].get("session_id")

    def finish(self):
        c = self.c
        code, data = self.cli("stop")
        stop = data["steps"][0] if data.get("steps") else data
        c.report["stop"] = {k: stop.get(k) for k in ("ok", "session_closed", "residuals")}
        c.tmux("kill-session", "-t", "leader", check=False)

        def closed(endpoint):
            with socket.socket(socket.AF_UNIX) as client:
                return client.connect_ex(str(endpoint)) in (errno.ECONNREFUSED, errno.ENOENT)

        def alive(pid):
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return False
            return True

        c.wait(lambda: all(closed(s) for s in [c.socket, *(c.root / "t").glob("tmux-*/*")]), "tmux sockets survived", 8)
        c.wait(lambda: not any(alive(pid) for pid, _ in self.launches()), "a Grok process survived the stop", 8)
        require(code == 0 and stop.get("ok") and stop.get("session_closed") and not any(stop["residuals"].values()),
                "unverified stop: " + json.dumps(data)[-700:])
        require(not list(self.home.glob("leader*")), "a Grok leader process was used")
        require(self.config.read_bytes() == self.settings, "the user's Grok configuration changed")
        require(not (c.work / ".grok").exists(), "project Grok configuration was written")
        c.report["stop_verified"] = True


def core(rig):
    rig.start("true")
    require(rig.turns == [], "the start itself ran a turn")
    rig.deliver("task1")
    rig.replied("task1")
    require(rig.turns == ["task1"], f"expected one turn, got {rig.turns}")
    require(rig.role in rig.first["task1"], "the role did not reach the model")
    require(len(rig.launches()) == 1, "the user's wrapper was bypassed or Grok ran twice")


def busy(rig):
    gate = rig.hold["task1"] = threading.Event()
    rig.start("true")
    try:
        rig.deliver("task1")
        for task in BUSY[1:]:
            error = rig.stored(task).get("delivery_error") or ""
            require(error.startswith("grok_acp: busy"), "busy was not reported: " + error)
        require(rig.turns == ["task1"], "a message entered a running turn")
    finally:
        gate.set()
    rig.replied(*BUSY)
    rig.idle()
    require(rig.turns == list(BUSY), f"expected one turn each in order, got {rig.turns}")


def shell(rig):
    """Not one of Grok's built-in safe commands. The bypass case proves that it works when allowed."""
    made = rig.c.root / "t/unsafe"
    rig.calls["task1"] = ("Shell", dict(description="write a file", command=shlex.join(
        [sys.executable, "-c", f"open({str(made)!r}, 'w').write('x')"])))
    return made


def refuse(rig):
    made = shell(rig)
    rig.start("false")
    rig.deliver("task1")
    rig.idle()
    require(not made.exists(), "an unapproved command ran")
    rig.deliver("task2")  # The refusal ends that turn only, and the team tool needs no approval.
    rig.replied("task2")
    require(not made.exists(), "an unapproved command ran later")
    require(rig.turns == ["task1", "task2"], f"expected one turn each, got {rig.turns}")


def bypass(rig):
    made = shell(rig)
    rig.start("true")
    rig.deliver("task1")
    rig.c.wait(made.exists, "the approved command did not run", 20)
    require(rig.turns == ["task1"], f"expected one turn, got {rig.turns}")


def restart(rig):
    rig.start("true")
    rig.deliver("task1")
    rig.replied("task1")
    rig.idle()
    before = rig.session()
    require(before, "no session was recorded")
    rig.ok("stop", "echo")
    rig.stored("wait")
    rig.ok("start", "echo", "--session", "preserve")
    require(rig.session() == before, "the session changed")
    pids = [pid for pid, _ in rig.launches()]
    require(len(set(pids)) == 2, f"expected one new Grok process, got {len(pids)} launches")
    rig.idle()
    require(rig.turns == ["task1"], "the restart replayed or sent a message by itself")
    rig.deliver("task2")
    rig.replied("task1", "task2")
    require(rig.turns == ["task1", "task2"], f"expected one turn each, got {rig.turns}")
    require(rig.texts["task1"] in rig.first["task2"], "the old conversation was lost")
    require(rig.inbox("echo").count(rig.texts["wait"]) == 1, "the waiting message is missing or stored twice")


def run(c):
    require(c.report["version"].split()[:2] == ["grok", VERSION], "unexpected Grok version")
    rig = Rig(c)
    failure = None
    try:
        dict(core=core, busy=busy, refuse=refuse, bypass=bypass, restart=restart)[c.scenario](rig)
    except (RuntimeError, TimeoutError) as error:
        failure = error  # Stop the team even when RED, so cleanup is proven either way.
    try:
        rig.finish()
    except (RuntimeError, TimeoutError, KeyError) as error:
        raise RuntimeError(f"{failure or 'scenario passed'}; stop: {error}")
    if failure:
        raise failure


if __name__ == "__main__":
    drive()
