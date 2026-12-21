"""backend:e2e-offline-structured-inbox-wakeup lane: structured leaders kept by `--host process`.

Each case is a GUI (this driver) holding the host's stdio, never a tmux pane. The leader starts
a tmux worker from its own native shell, the worker replies through the real Team MCP tool, and
the reply must open a *new* leader turn exactly once (after the held turn when busy). The Pi
cases reuse the M36 pi_rpc team script with the process-host launch spelling. The Codex cases
speak native app-server JSON-RPC to the host; the exact frontend framing awaits
CORE_API_CONTRACT.md and is assumed transparent here. `-uds` cases run under pin-uds.sb.
"""
import json
import os
from pathlib import Path
import shlex
import signal
import subprocess
import threading
import time

import appserver as A
import pi_rpc as P
from core import require
from wire import Reply

MCP = "mcp__team_orchestrator"
HOST = ["--host", "process"]
OriginalClient = P.Client


class HostClient(OriginalClient):
    """`team-agent pi --mode rpc --host process` as the first frontend; reattach stays M36 raw."""

    def __init__(self, c, seat=None):
        if seat:
            return OriginalClient.__init__(self, c, seat)
        self.c = c
        self.argv = ["pi", "--mode", "rpc", *HOST]
        self.p = P.spawn(c, *self.argv)
        self.expected, self.responses, self.order = {}, {}, []
        self.updates, self.events = [], []
        self.reading = threading.Event()
        self.reading.set()
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()


def no_leader_pane(c):
    receiver = P.roster(c)["leader_receiver"]
    require(receiver.get("status") == "attached" and not receiver.get("pane_id")
            and not receiver.get("tmux_socket"), "a process host must not own a leader pane")
    return receiver


def case_tree(c):
    rows = [line.split(None, 2) for line in c.call("ps", "-axo", "pid=,ppid=,command=").splitlines()]
    return [(int(p), int(pp), cmd) for p, pp, cmd in rows if str(c.root) in cmd]


def pi_case(c, busy):
    P.prepare(c)
    c.report["pi_version"] = c.call("pi", "--version")
    verify_audit = P.audit(c)
    c.scenario = "busy" if busy else "pi-process"  # the M36 team script keys on these names
    P.Client = HostClient
    try:
        team = P.Team(c)
        team.boot()
        team.exchange(1)
        if busy:
            team.exchange(2)
    finally:
        P.Client = OriginalClient
    receiver = no_leader_pane(c)
    require(receiver.get("pi_rpc"), "the process host publishes its structured channel")
    worker = P.inspect_seat(c, "echo", True)  # members stay in tmux
    P.check_history(team.front, [team.launch, team.answer(1)])
    team.action(team.front, "stop", P.command("stop"))
    c.wait(lambda: P.exited(c, worker), "worker survived the team stop")
    require(team.front.idle(), "the leader outlives its team stop")
    session = P.identity(team.front.idle())
    team.front.close()
    after = OriginalClient(c, "leader")  # M36 raw `pi-rpc attach` is unchanged
    require(P.identity(after.idle()) == session, "reattach changed the leader session")
    after.close()
    verify_audit([worker], True)
    # Only this case's own leader Pi: its argv names this case root; the worker already exited.
    natives = [p for p, _, cmd in case_tree(c) if "--mode rpc" in cmd and "__pi-rpc-relay" not in cmd
               and not cmd.startswith("team-agent")]
    require(natives, "no leader Pi process found for this case")
    for pid in natives:
        os.kill(pid, signal.SIGTERM)
    c.wait(lambda: not P.leaders(c), "leader still published after its host exited", 20)
    c.report.update(host="process", leader_pane=False, stop_verified=True, host_closed=True)


class CodexLeader:
    def __init__(self, c, busy):
        self.c, self.busy = c, busy
        self.role, self.boot = "ROLE" + c.token, "M39:BOOT" + c.token
        self.task, self.answer = "TASK1" + c.token, "ANSWER1" + c.token
        self.steps, self.receipts, self.lock = {}, {}, threading.Lock()
        self.release = threading.Event()
        self.commands = {
            "start": P.command("start", "echo", "--provider", "codex_app_server", "--model", "gpt-5.5", "--role", self.role),
            "send1": P.command("send", "--detail", "echo", self.task),
            "stop": P.command("stop"),
        }
        self.expected = {step: shlex.join(cmd) + f" > ../{step}.json" for step, cmd in self.commands.items()}
        c.wire.script = self.script

    def once(self, step, request):
        with self.lock:
            require(step not in self.steps, "duplicate model step " + step)
            self.steps[step] = request

    def shell(self, step, escalate=False):
        args = dict(cmd=self.expected[step], yield_time_ms=60000)
        if escalate:
            args.update(sandbox_permissions="require_escalated", justification="isolated fixture action")
        return Reply(tool="exec_command", call_id=step + ("-esc" if escalate else ""), args=args)

    def receipt(self, step):
        data = json.loads((self.c.root / (step + ".json")).read_text())
        self.receipts[step] = data
        require(data["ok"], "failed " + step)
        return data

    def script(self, request):
        body = request["body"]
        items = body["input"]
        developer = " ".join(json.dumps(m["content"]) for m in items if m.get("role") == "developer")
        worker = "Team Agent worker `echo`" in developer
        last = items[-1]
        users = [A.text_of(x) for x in items if x.get("role") == "user"]
        if last.get("type") == "function_call_output":
            step = last["call_id"].replace("-esc", "")
            out = json.dumps(last["output"])
            if "sandbox_apply" in out and not last["call_id"].endswith("-esc"):
                return self.shell(step, escalate=True)  # nested sandbox refused: ask the GUI
            self.once("result:" + step, request)
            if step == "reply1":
                require(worker, "reply result under the leader")
                return Reply(text="REPLIED")
            require(not worker and "exited with code 0" in out, "leader shell failed: " + step)
            self.receipt(step)
            if step == "start":
                return self.shell("send1")
            if step == "send1":
                # Busy: keep the leader's boot turn open until the worker's reply is stored.
                return Reply(text="SENT", hold=self.release if self.busy else None)
            return Reply(text="STOPPED")
        text = users[-1] if users else ""
        if not worker and self.boot in text:
            self.once("boot", request)
            require(self.role not in json.dumps(items), "worker role leaked into the leader")
            return self.shell("start")
        if worker and "Team Agent message from leader" in text and self.task in text:
            self.once("worker1", request)
            require(self.role in developer, "worker role must be a developer instruction")
            return Reply(namespace=MCP, tool="send_message", call_id="reply1",
                         args=dict(to="leader", content=self.answer))
        if not worker and "Team Agent message from echo" in text and self.answer in text:
            self.once("leader1", request)
            return self.shell("stop")
        raise RuntimeError("unexpected Codex request")


def codex_case(c, busy):
    A.configure(c, mcp=False)
    leader = CodexLeader(c, busy)
    host = subprocess.Popen(["team-agent", "codex", "--mode", "app-server", *HOST], cwd=c.work, env=c.env,
                            text=True, bufsize=1, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.DEVNULL)

    def approve(msg):
        command = json.dumps(msg.get("params", {}))
        ok = any(shlex.join(cmd) in command for cmd in leader.commands.values())
        return {"decision": "accept" if ok else "decline"}

    gui = A.Client(host, approve)
    try:
        reply = gui.request("initialize", {"clientInfo": {"name": "m39-gui", "title": None, "version": "0"},
                                           "capabilities": {"experimentalApi": True, "requestAttestation": False}})
        if "result" in reply:
            gui.notify("initialized")
        threads = gui.request("thread/loaded/list")["result"]["data"]
        require(len(threads) == 1, "the host binds exactly one native thread")
        tid = threads[0]
        no_leader_pane(c)
        m = gui.mark()
        boot = gui.request("turn/start", dict(threadId=tid, input=A.text_input(leader.boot)))["result"]["turn"]["id"]
        c.wait(lambda: "result:send1" in leader.steps, "leader start/send", 120)
        c.wait(lambda: "result:reply1" in leader.steps, "worker Team MCP reply", 60)
        if busy:
            time.sleep(1.0)
            require(not gui.wait(A.user_item(leader.answer), 0.2, m), "a reply never steers the busy turn")
            leader.release.set()
        require(gui.wait(A.completed(boot), 30, m), "boot turn completes")
        item = gui.wait(A.user_item(leader.answer), 30, m)
        require(item and item["params"]["turnId"] != boot, "the reply opens a new leader turn")
        c.wait(lambda: "result:stop" in leader.steps, "leader stop", 60)
        stop, = leader.receipts["stop"]["steps"]
        require(stop["ok"] and stop["residuals"] == {"owned_files": [], "processes": [], "sessions": []},
                "unclean member stop")
        replies = [r for r in c.wire.records if leader.answer in json.dumps(r["body"]["input"][-1:])]
        require(len(replies) == 1, "the reply reached the leader exactly once")
        for name, sender, marker in (("echo", "leader", leader.task), ("leader", "echo", leader.answer)):
            match, = [x for x in P.inbox(c, name) if x["content"] == marker]
            require(match["sender"] == sender, "inbox identity")
        require(host.poll() is None, "the leader host outlives its team stop")
        c.report.update(host="process", leader_pane=False, round_trips=1, busy=busy, new_turn=True)
    finally:
        host.send_signal(signal.SIGTERM)  # close this case's own host
        try:
            c.report["host_exit"] = host.wait(20)
        except subprocess.TimeoutExpired:
            host.kill()
            c.report["host_exit"] = "killed"
    require(c.report["host_exit"] in (0, -signal.SIGTERM, 128 + signal.SIGTERM), "host did not close")
    c.wait(lambda: not P.leaders(c), "leader still published after its host closed", 20)
    c.report["host_closed"] = True


def run(c):
    busy = "busy" in c.scenario
    if c.scenario.startswith("pi-"):
        return pi_case(c, busy)
    return codex_case(c, busy)
