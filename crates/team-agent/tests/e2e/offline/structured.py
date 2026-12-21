"""backend:e2e-offline-structured-inbox-wakeup lane: structured and paired external leaders.

Spelling and fields follow CORE_API_CONTRACT.md (core 493e0fd8). Process cases: a GUI (this
driver) holds the stdio of `team-agent pi --mode rpc --host process` or `team-agent codex --mode
app-server --host process --jsonl-envelope`, never a tmux pane. The leader starts a tmux worker
from its own native shell, the worker replies through the real Team MCP tool, and the reply must
open a *new* leader turn exactly once (after the held turn when busy). The Codex GUI may only
send thread/read, thread/queue/list and thread/queue/add on the pinned thread, so it boots the
leader with thread/queue/add and answers no approvals (the case CODEX_HOME runs approval-free
inside the sandbox). The host is the detached `leader_receiver.host_pid`: closing the frontend
must not stop it, `team-agent stop` must not stop it, and the case closes it with SIGTERM.
Pair cases: an already-running native conversation pairs itself from its own shell
(`pair-leader codex --remote unix://...` inside a real `codex app-server`, or `pair-leader pi`
inside `pi --mode rpc -e ./pi-inbound.ts` exported by `team-agent structured pi-extension`) and
receives through `codex queue` / the Pi bridge. `-uds` cases run under pin-uds.sb.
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
KINDS = {"activity", "delta", "tool", "request", "response", "turn_complete", "error"}
OriginalClient = P.Client
ROUTES = ("codex_queue", "codex_app_server", "pi_bridge", "pi_rpc")


class HostClient(OriginalClient):
    """A frontend on this stdio: the process-host launch, `structured attach`, or a plain Pi."""

    def __init__(self, c, seat=None, argv=None, program="team-agent"):
        self.c = c
        if seat:  # reattach to a process host is the structured attach, not M36 `pi-rpc attach`
            argv = ["structured", "attach", seat, "--team", "current"]
        self.argv = argv or ["pi", "--mode", "rpc", *HOST]
        self.p = subprocess.Popen([program, *self.argv], cwd=c.work, env=c.env, stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.expected, self.responses, self.order = {}, {}, []
        self.updates, self.events = [], []
        self.reading = threading.Event()
        self.reading.set()
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()


class PlainPi(HostClient):
    """The user's own `pi --mode rpc -e ./pi-inbound.ts`; no Team Agent frontend involved."""

    def __init__(self, c, ext):
        super().__init__(c, argv=[*P.ARGS, "-e", str(ext)], program="pi")

    def prompt(self, text):
        self.request("prompt", message=text)

    def _read(self):
        try:
            for line in self.p.stdout:
                data = json.loads(line.decode("utf8"))
                if data.get("type") == "response":
                    key = data.get("id")
                    require(self.expected.pop(key, None) == data["command"], "stray command response")
                    self.order.append(key)
                    self.responses[key] = data
                else:
                    self.events.append(data.get("type"))
        except Exception as exc:
            self.c.wire.error = exc


def alive(c, pid):
    stat = c.call("ps", "-p", str(pid), "-o", "stat=", check=False)
    return bool(stat) and not stat.startswith("Z")


def process_host(c):
    receiver = P.roster(c)["leader_receiver"]
    require(receiver.get("host") == "process" and receiver.get("mode") == "structured"
            and receiver.get("status") == "attached" and not receiver.get("pane_id")
            and not receiver.get("tmux_socket") and receiver.get("host_birth"),
            "a process host must not own a leader pane")
    pid = int(receiver["host_pid"])
    require(alive(c, pid), "published host is not running")
    return receiver, pid


def close_host(c, pid):
    require(alive(c, pid), "the host stopped before it was closed")
    os.kill(pid, signal.SIGTERM)  # this case's own published host
    c.wait(lambda: not alive(c, pid), "host did not close", 20)
    c.wait(lambda: not P.leaders(c), "leader still published after its host closed", 20)
    c.report["host_closed"] = True


def strip_ref(text):
    return text.split("\n[Team Agent inbox: ", 1)[0]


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
    receiver, pid = process_host(c)
    require(receiver.get("pi_rpc"), "the process host publishes its structured channel")
    worker = P.inspect_seat(c, "echo", True)  # members stay in tmux
    P.check_history(team.front, [team.launch, team.answer(1)])
    team.action(team.front, "stop", P.command("stop"))
    c.wait(lambda: P.exited(c, worker), "worker survived the team stop")
    require(team.front.idle() and alive(c, pid), "the leader outlives its team stop")
    session = P.identity(team.front.idle())
    team.front.close()
    require(alive(c, pid), "closing the frontend stopped the host")
    after = HostClient(c, "leader")
    require(P.identity(after.idle()) == session, "reattach changed the leader session")
    after.close()
    require(alive(c, pid), "closing a reattached frontend stopped the host")
    verify_audit([worker], True)
    close_host(c, pid)
    c.report.update(host="process", leader_pane=False, stop_verified=True, frontend_closed_host_alive=True)


class Envelope:
    """GUI side of `--jsonl-envelope`: check each v1 envelope, hand its native payload on."""

    def __init__(self, proc):
        self.proc, self.stdin, self.stdout, self.envelopes = proc, proc.stdin, self, []

    def readline(self):
        line = self.proc.stdout.readline()
        if not line:
            return line
        e = json.loads(line)
        require(e["v"] == 1 and e["provider"] == "codex" and e["seq"] == len(self.envelopes) + 1
                and e["kind"] in KINDS and "payload" in e, "malformed envelope")
        require(not self.envelopes or e["generation"] == self.envelopes[0]["generation"], "generation changed")
        self.envelopes.append(e)
        return json.dumps(e["payload"])


class CodexLeader:
    def __init__(self, c, busy, remote=None):
        self.c, self.busy, self.remote = c, busy, remote
        self.role, self.boot = "ROLE" + c.token, "M39:BOOT" + c.token
        self.task, self.answer = "TASK1" + c.token, "ANSWER1" + c.token
        self.steps, self.receipts, self.lock = {}, {}, threading.Lock()
        self.release = threading.Event()
        self.commands = {
            "start": P.command("start", "echo", "--provider", "codex_app_server", "--model", "gpt-5.5", "--role", self.role),
            "send1": P.command("send", "--detail", "echo", self.task),
            "stop": P.command("stop"),
        }
        if remote:
            self.commands["pair"] = ["team-agent", "pair-leader", "codex", "--team", "current", "--remote", remote]
            self.commands["unpair"] = ["team-agent", "unpair-leader", "--team", "current"]
        # A paired conversation authorizes each command by matching its argv to the outstanding
        # exec_command, so it runs the documented commands verbatim (no shell redirection; zsh
        # execs a simple command in place) and the receipt is read from the tool output.
        self.expected = {step: shlex.join(cmd) + ("" if remote else f" > ../{step}.json")
                         for step, cmd in self.commands.items()}
        self.after = {"pair": "start", "start": "send1", "stop": "unpair" if remote else None}
        c.wire.script = self.script

    def once(self, step, request):
        with self.lock:
            require(step not in self.steps, "duplicate model step " + step)
            self.steps[step] = request

    def shell(self, step):
        return Reply(tool="exec_command", call_id=step, args=dict(cmd=self.expected[step], yield_time_ms=60000))

    def receipt(self, step, output):
        if self.remote:
            text = output if isinstance(output, str) else json.dumps(output)
            text = text.split("Output:\n", 1)[-1]
            data = json.JSONDecoder().raw_decode(text[text.index("{"):])[0]
        else:
            data = json.loads((self.c.root / (step + ".json")).read_text())
        self.receipts[step] = data
        require(data["ok"], "failed " + step)
        return data

    def script(self, request):
        items = request["body"]["input"]
        developer = " ".join(json.dumps(m["content"]) for m in items if m.get("role") == "developer")
        worker = "Team Agent worker `echo`" in developer
        last = items[-1]
        users = [A.text_of(x) for x in items if x.get("role") == "user"]
        if last.get("type") == "function_call_output":
            step = last["call_id"]
            out = json.dumps(last["output"])
            self.once("result:" + step, request)
            if step == "reply1":
                require(worker, "reply result under the leader")
                return Reply(text="REPLIED")
            require(not worker and "exited with code 0" in out, f"leader shell failed: {step}: {out[-400:]}")
            self.receipt(step, last["output"])
            if self.after.get(step):
                return self.shell(self.after[step])
            if step == "send1":
                # Busy: keep the leader's boot turn open until the worker's reply is stored.
                return Reply(text="SENT", hold=self.release if self.busy else None)
            return Reply(text="DONE")
        text = users[-1] if users else ""
        if not worker and self.boot in text:
            self.once("boot", request)
            require(self.role not in json.dumps(items), "worker role leaked into the leader")
            return self.shell("pair" if self.remote else "start")
        if worker and "Team Agent message from leader" in text and self.task in text:
            self.once("worker1", request)
            require(self.role in developer, "worker role must be a developer instruction")
            return Reply(namespace=MCP, tool="send_message", call_id="reply1",
                         args=dict(to="leader", content=self.answer))
        if not worker and "Team Agent message from echo" in text and self.answer in text:
            self.once("leader1", request)
            return self.shell("stop")
        raise RuntimeError("unexpected Codex request")

    def finish(self, gui, boot, since):
        c = self.c
        c.wait(lambda: "result:send1" in self.steps, "leader start/send", 120)
        c.wait(lambda: "result:reply1" in self.steps, "worker Team MCP reply", 60)
        if self.busy:
            time.sleep(1.0)
            require(not gui.wait(A.user_item(self.answer), 0.2, since), "a reply never steers the busy turn")
            self.release.set()
        require(gui.wait(A.completed(boot), 30, since), "boot turn completes")
        item = gui.wait(A.user_item(self.answer), 30, since)
        require(item and item["params"]["turnId"] != boot, "the reply opens a new leader turn")
        c.wait(lambda: "result:" + ("unpair" if self.remote else "stop") in self.steps, "leader stop", 60)
        stop, = self.receipts["stop"]["steps"]
        require(stop["ok"] and stop["residuals"] == {"owned_files": [], "processes": [], "sessions": []},
                "unclean member stop")
        replies = [r for r in c.wire.records if self.answer in json.dumps(r["body"]["input"][-1:])]
        require(len(replies) == 1, "the reply reached the leader exactly once")
        for name, sender, marker in (("echo", "leader", self.task), ("leader", "echo", self.answer)):
            match, = [x for x in P.inbox(c, name) if x["content"] == marker]
            require(match["sender"] == sender, "inbox identity")

    @property
    def route(self):
        """The worker's send_message receipt names the leader route."""
        out = json.dumps(self.steps["result:reply1"]["body"]["input"][-1].get("output"))
        return next((r for r in ROUTES if r in out), None)


def approval_free(c):
    """The case's own CODEX_HOME: no nested seatbelt, no approvals (the GUI cannot answer them)."""
    config = c.root / "codex" / "config.toml"
    config.write_text('approval_policy = "never"\nsandbox_mode = "danger-full-access"\n' + config.read_text())


def codex_case(c, busy):
    A.configure(c, mcp=False)
    approval_free(c)
    leader = CodexLeader(c, busy)
    host = subprocess.Popen(["team-agent", "codex", "--mode", "app-server", *HOST, "--jsonl-envelope"],
                            cwd=c.work, env=c.env, text=True, bufsize=1, stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    frames = Envelope(host)
    gui = A.Client(frames)  # answers nothing
    pid = None
    try:
        c.wait(lambda: frames.envelopes, "no opening state snapshot", 30)
        first = frames.envelopes[0]
        tid = first["payload"].get("sessionId")
        require(first["kind"] == "activity" and tid and first["payload"].get("busy") is False,
                "a current binding starts with a state snapshot")
        _, pid = process_host(c)
        m = gui.mark()
        queued = gui.request("thread/queue/add", dict(threadId=tid, clientUserMessageId="boot" + c.token,
                                                      input=A.text_input(leader.boot)))
        require(queued.get("result", {}).get("queuedSubmission", {}).get("id"), "the GUI queues on the pinned thread")
        started = gui.wait(A.user_item(leader.boot), 30, m)
        require(started, "the queued boot opens a turn")
        boot = started["params"]["turnId"]
        leader.finish(gui, boot, m)
        require(alive(c, pid), "the leader host outlives its team stop")
        c.report.update(host="process", leader_pane=False, round_trips=1, busy=busy, new_turn=True,
                        envelopes=len(frames.envelopes), route=leader.route)
    finally:
        try:
            host.stdin.close()  # the GUI departs: a disconnect, not a stop
            c.report["frontend_exit"] = host.wait(20)
        except (OSError, subprocess.TimeoutExpired):
            host.kill()
            c.report["frontend_exit"] = "killed"
    require(pid and alive(c, pid), "closing the frontend stopped the host")
    c.report["frontend_closed_host_alive"] = True
    close_host(c, pid)


def external(c, provider):
    receiver = P.roster(c)["leader_receiver"]
    require(receiver.get("host") == "external" and receiver.get("mode") == "external_conversation"
            and receiver.get("provider") == provider and not receiver.get("pane_id"), "not an external pairing")
    return receiver


def codex_pair_case(c):
    A.configure(c, mcp=False)
    approval_free(c)
    sock = c.root / "t" / "a.sock"
    remote = f"unix://{sock}"
    # No login shell, as Team Agent launches Codex itself: path_helper would put the setuid
    # /bin/ps (refused by seatbelt) ahead of the case's copy. Outside the sandbox it is moot.
    server = subprocess.Popen(["codex", "-c", "allow_login_shell=false", "app-server", "--listen", remote],
                              env=c.env, cwd=c.work, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    app = None
    try:
        c.wait(sock.exists, "listening socket", 15)
        c.report["socket_kind"] = ("symlink -> " + os.readlink(sock)) if sock.is_symlink() else \
            ("socket" if sock.is_socket() else oct(os.lstat(sock).st_mode))
        app = A.uds_client(sock)  # stands in for the Codex App: owns the thread
        A.init(app, "m39-app")
        tid = A.start_thread(app, c)
        leader = CodexLeader(c, False, remote)
        m = app.mark()
        boot = app.request("turn/start", dict(threadId=tid, input=A.text_input(leader.boot)))["result"]["turn"]["id"]
        c.wait(lambda: "result:pair" in leader.steps, "pair-leader from the native shell", 60)
        paired = leader.receipts["pair"]
        require(paired["status"] == "paired" and paired["provider"] == "codex", "pairing receipt")
        receiver = external(c, "codex")
        require(receiver["external"]["session"] == tid and receiver["external"]["remote"] == remote,
                "paired the wrong conversation")
        leader.finish(app, boot, m)
        require(leader.route == "codex_queue", "the paired Codex App receives through codex queue")
        unpaired = leader.receipts["unpair"]
        require(unpaired["status"] == "unpaired", "unpair receipt")
        require(server.poll() is None, "unpair never quits the external application")
        delivered, = [r for r in P.inbox(c, "leader") if r["content"] == leader.answer]
        c.report.update(host="external", paired=True, unpaired=True, round_trips=1, new_turn=True,
                        route=leader.route, leader_record=delivered["message_id"])
    finally:
        if app:
            app.t.close()
        server.send_signal(signal.SIGTERM)
        try:
            c.report["app_exit"] = server.wait(15)
        except subprocess.TimeoutExpired:
            server.kill()
            c.report["app_exit"] = "killed"
    c.wait(lambda: not P.leaders(c), "leader still published after unpair", 20)


def pi_pair_case(c):
    P.prepare(c)
    c.report["pi_version"] = c.call("pi", "--version")
    ext = c.work / "pi-inbound.ts"
    ext.write_text(c.call("team-agent", "structured", "pi-extension"))
    token, role = c.token, "ROLE" + c.token
    boot, task, answer = "BOOT" + token, "TASK1" + token, "ANSWER1" + token
    steps = {}
    cmds = {
        "pair": ["team-agent", "pair-leader", "pi", "--team", "current"],
        "start": [*P.start(role), "--cli-args", json.dumps(P.ARGS)],
        "send1": P.send(task),
        "stop": P.command("stop"),
        "unpair": ["team-agent", "unpair-leader", "--team", "current"],
    }
    after = {"pair": "start", "start": "send1", "stop": "unpair"}

    def bash(step):
        return Reply(tool="bash", call_id=step, args={"command": shlex.join(cmds[step]) + f" > ../{step}.json"})

    def receipt(step, output=""):
        try:
            data = json.loads((c.root / (step + ".json")).read_text())
        except ValueError:
            raise RuntimeError(f"{step}: {output[-400:]}") from None
        require(data["ok"], "failed " + step)
        steps["receipt:" + step] = data
        return data

    def script(request):
        b = request["body"]
        messages = b["messages"]
        system = " ".join(str(m["content"]) for m in messages if m["role"] == "system")
        worker = role in system
        last = messages[-1]
        turns = [strip_ref(t) for t in P.users(messages)]
        result = messages[-2] if last["role"] == "user" else last
        # A follow-up can arrive on the same POST as the preceding tool result.
        if result["role"] == "tool" and result["tool_call_id"] not in steps:
            step = result["tool_call_id"]
            steps[step] = request
            if step == "reply1":
                require(worker, "reply result under the leader")
                return Reply(text="REPLIED")
            require(not worker, "leader command executed by worker")
            receipt(step, str(result["content"]))
            if last["role"] == "tool":
                return bash(after[step]) if step in after else Reply(text="DONE" if step == "unpair" else "SENT")
        text = turns[-1] if turns else ""
        if not worker and text == boot:
            require("boot" not in steps, "duplicate boot")
            steps["boot"] = request
            return bash("pair")
        if worker and text == "Team Agent message from leader:\n\n" + task:
            steps["worker1"] = request
            return Reply(tool=P.MCP[0], args={"to": "leader", "content": answer}, call_id="reply1")
        if not worker and text == "Team Agent message from echo:\n\n" + answer:
            require("leader1" not in steps and turns.count(text) == 1 and turns[0] == boot,
                    "the reply reached the same leader conversation exactly once")
            steps["leader1"] = request
            return bash("stop")
        if last["role"] == "tool":
            return Reply(text="ACK")
        raise RuntimeError("unexpected Pi user message")

    c.wire.script = script
    front = PlainPi(c, ext)
    try:
        front.prompt(boot)
        c.wait(lambda: "send1" in steps, "pair, start and send from the native shell", 90)
        paired = steps["receipt:pair"]
        require(paired["status"] == "paired" and paired["provider"] == "pi", "pairing receipt")
        receiver = external(c, "pi")
        require(int(receiver["host_pid"]) == front.p.pid, "paired a process other than this Pi")
        c.wait(lambda: "reply1" in steps, "worker Team MCP reply", 60)
        reply = json.loads(next(m for m in steps["reply1"]["body"]["messages"]
                                if m.get("tool_call_id") == "reply1")["content"])
        require(reply["live"] and reply["route"] == "pi_bridge" and reply["disposition"] == "started",
                "the bridge started a new turn")
        c.wait(lambda: "unpair" in steps, "leader stop and unpair", 60)
        require(steps["receipt:unpair"]["status"] == "unpaired", "unpair receipt")
        require(front.p.poll() is None, "unpair never quits the external application")
        front.idle()
        c.report.update(host="external", paired=True, unpaired=True, round_trips=1, new_turn=True,
                        route=reply["route"], disposition=reply["disposition"])
    finally:
        front.close()
    c.wait(lambda: not P.leaders(c), "leader still published after unpair", 20)


def run(c):
    busy = "busy" in c.scenario
    if c.scenario == "pi-pair":
        return pi_pair_case(c)
    if c.scenario == "codex-pair-uds":
        return codex_pair_case(c)
    if c.scenario.startswith("pi-"):
        return pi_case(c, busy)
    return codex_case(c, busy)
