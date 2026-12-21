"""M40: a Pi RPC worker leads its own Pi RPC sub-team. Imported only by the preflighted sandbox driver.

Field pitfall this case exists for (live dogfood, 0.7.5-local-c6bd5d48, 2026-12-21T14:33Z..14:39Z):
- A tmux leader (pane %8, default socket) ran `team-agent start astra-rpc --team rpc-demo
  --provider pi --cli-args '["--mode","rpc"]'`; `doctor --team rpc-demo` passed 6/6.
- astra-rpc, from its own relay pane %0 on the team socket, ran `team-agent start sub-echo
  --team rpc-sub --provider pi --cli-args '["--mode","rpc"]'` (ok, leader_bind_ok) and sent
  sub-echo a token. The sub-team recorded `leader_receiver.attached pane_id=%0`: a TUI pane
  receiver on the RPC relay's own pane, not astra-rpc's RPC channel.
- sub-echo replied `RPC-ECHO-OK-734` after 4 s. The inbox record says `rescue=scheduled,
  rescue_detail=awaiting_check` (phase physical): the reply was pasted as raw terminal text
  into the relay pane (the user saw `Team Agent message from sub-echo:` / `RPC-ECHO-OK-734`
  on screen) and never became a turn in astra-rpc's Pi RPC conversation (55 s+, found only
  by a manual inbox check).
- `doctor --team rpc-sub` from %8 reported L6 FAIL `registered unbound@<team socket>; caller
  %8@default; leader unreachable: leader has no tmux pane`, L3 PASS `0/0 running ()` and L5
  PASS `0 routes:  dialect`. Offline, c6bd5d48 prints exactly that once the sub-team is
  stopped (from any caller, RPC or TUI sub-seat). While sub-echo runs, the same doctor says
  1/1 and 1 route but L6 PASS `leader <relay pane> reachable`: it certifies the very pane
  that receives the raw paste.
No offline suite covered this: M35/M36 lanes run one team and never let a seat lead a
sub-team; the nested Rust suites use TUI stubs and expect `submission: physical` into the
nested leader's pane, which is exactly the forbidden fallback when that pane is an RPC relay.

Contract checked here, all through real Pi 1.8.0 tools against the loopback mock:
(a) sub-team doctor L6 PASS from every caller (driver, parent, worker-a), never unbound and
    never certifying worker-a's relay pane as a terminal receiver;
(b) sub-team doctor L3 `1/1 running (sub-echo)` and L5 `1 routes` while sub-echo runs;
(c) sub-echo's reply is a native pi_rpc delivery and a new model turn of worker-a without
    any inbox call, and no raw paste/keys reach worker-a's relay pane;
(d) both teams stop cleanly and the fixture closes without forced cleanup.
"""
import errno
import json
import os
import shlex
import socket
import time
from pathlib import Path

from core import require
from pi import prepare
from pi_rpc import ARGS, MCP, audit, users
from wire import Reply

PUSH_WAIT = 20  # the field waited 55 s; a live RPC push lands within a second


class Nested:
    def __init__(self, c):
        self.c = c
        t = c.token
        self.role_a, self.role_s = "ROLEA" + t, "ROLES" + t
        self.boot, self.teardown = "BOOT" + t, "CONTROL_teardown" + t
        self.task, self.ping, self.reply = "TASK" + t, "PING" + t, "REPLY" + t
        self.halt, self.stopped = "TEARDOWN" + t, "SUBSTOPPED" + t
        self.seen, self.texts = {}, {}
        self.sub_args = ARGS if c.scenario == "rpc" else ["--offline", "--no-skills"]
        c.report.update(campaign=t, sub_rpc=c.scenario == "rpc")
        c.wire.script = self.script

    def cli(self, *args):
        return ["team-agent", *args, "--workspace", str(self.c.work), "--json"]

    def bash(self, step, line):
        return Reply(tool="bash", args={"command": line}, call_id=step)

    def start(self, seat, team, role, args):
        return shlex.join(self.cli("start", seat, "--team", team, "--provider", "pi", "--model",
                                   "m35/m35-chat", "--bypass", "true", "--role", role,
                                   "--cli-args", json.dumps(args))) + f" > ../{seat}.start.json"

    def send(self, step, seat, team, text):
        return shlex.join(self.cli("send", "--detail", seat, text, "--team", team)) + f" > ../{step}.json"

    def doctor(self, name, team="sub-team"):
        return shlex.join(self.cli("doctor", "--team", team)) + f" > ../doctor.{name}.json || true"

    def stop(self, step, team):
        return shlex.join(self.cli("stop", "--team", team)) + f" > ../{step}.json"

    def receipt(self, name):
        return json.loads((self.c.root / (name + ".json")).read_text())

    def once(self, step, request):
        require(step not in self.seen, "duplicate model step: " + step)
        self.seen[step] = request

    def script(self, request):
        b = request["body"]
        messages = b["messages"]
        names = [t["function"]["name"] for t in b["tools"]]
        system = " ".join(str(m["content"]) for m in messages if m["role"] == "system")
        require(request["path"] == "/v1/chat/completions" and b["model"] == "m35-chat"
                and "Team Agent" in system and "bash" in names
                and all(names.count(t) == 1 for t in MCP), "invalid model, prompt or advertised tools")
        who = "worker-a" if self.role_a in system else "sub-echo" if self.role_s in system else "leader"
        turns = users(messages)
        if who == "worker-a":
            pushed = [x for x in turns if self.reply in x]
            if pushed and "pushed" not in self.seen:
                self.seen["pushed"] = request
                self.texts["pushed"] = pushed[0]
        last = messages[-1]
        # A queued follow-up can arrive on the same POST as the preceding tool result.
        result = messages[-2] if last["role"] == "user" and len(messages) > 1 else last
        if result["role"] == "tool":
            step = result["tool_call_id"]
            self.once("result:" + step, request)
            return self.after(who, step, result["content"])
        require(last["role"] == "user", "unexpected model role")
        return self.prompt(who, turns[-1])

    def prompt(self, who, text):
        heading = "Team Agent message from "
        if who == "leader" and text == self.boot:
            return self.bash("startA", self.start("worker-a", "top", self.role_a, ARGS))
        if who == "leader" and text == self.teardown:
            # The field doctor ran from the parent leader's own terminal.
            return self.bash("teardown", self.doctor("parent") + " && "
                             + self.send("sendTeardown", "worker-a", "top", self.halt))
        if who == "leader" and text == heading + "worker-a:\n\n" + self.stopped:
            return self.bash("stopTop", self.stop("stopTop", "top"))
        if who == "worker-a" and text == heading + "leader:\n\n" + self.task:
            return self.bash("startSub", self.start("sub-echo", "sub-team", self.role_s, self.sub_args))
        if who == "worker-a" and text == heading + "leader:\n\n" + self.halt:
            return self.bash("stopSub", self.stop("stopSub", "sub-team"))
        if who == "worker-a" and self.reply in text:
            return Reply(text="GOT")
        if who == "sub-echo" and text.startswith(heading) and text.endswith(self.ping):
            self.once("sub-echo", None)
            self.texts["sub-echo"] = text
            return Reply(tool=MCP[0], args={"to": "leader", "content": self.reply}, call_id="replySub")
        raise RuntimeError(f"unexpected {who} user message")

    def after(self, who, step, content):
        expected = {"startA": "leader", "sendA": "leader", "teardown": "leader", "stopTop": "leader",
                    "startSub": "worker-a", "sendSub": "worker-a", "doctorW": "worker-a",
                    "stopSub": "worker-a", "replyStop": "worker-a", "replySub": "sub-echo"}
        require(expected.get(step) == who, f"tool result {step} under {who}")
        if step == "startA":
            row = self.receipt("worker-a.start")
            require(row["ok"] and row["steps"][0]["leader_bind_ok"], "leader did not start and bind worker-a")
            return self.bash("sendA", self.send("sendA", "worker-a", "top", self.task))
        if step == "startSub":
            row = self.receipt("sub-echo.start")
            self.c.report["sub_start"] = {k: row["steps"][0].get(k) for k in ("ok", "status", "leader_bind_ok")}
            require(row["ok"] and row["steps"][0]["leader_bind_ok"], "worker-a did not start and bind sub-echo")
            return self.bash("sendSub", self.send("sendSub", "sub-echo", "sub-team", self.ping))
        if step == "sendSub":
            require(self.receipt("sendSub")["ok"], "worker-a could not send to sub-echo")
            return self.bash("doctorW", self.doctor("worker"))
        if step == "stopSub":
            return Reply(tool=MCP[0], args={"to": "leader", "content": self.stopped}, call_id="replyStop")
        if step in ("replySub", "replyStop"):
            self.texts[step] = json.loads(content)
        return Reply(text={"stopTop": "STOPPED", "doctorW": "WAITING"}.get(step, "DONE"))

    def wait(self, step, timeout=60):
        return self.c.wait(lambda: self.seen.get(step), "missing Pi model step: " + step, timeout)

    def screen(self):
        return self.c.tmux("capture-pane", "-p", "-t", "leader", check=False)

    def type(self, text):
        self.c.tmux("send-keys", "-t", "leader", "-l", text)
        time.sleep(0.25)
        self.c.tmux("send-keys", "-t", "leader", "Enter")


def team(c, key):
    return json.loads((c.work / ".team/runtime/state.json").read_text())["teams"][key]


def seat(c, key, name):
    state = team(c, key)
    row = state["agents"][name]
    endpoint = Path(row.get("tmux_socket") or row.get("native_endpoint") or state["tmux_socket"])
    parents = {int(p): int(q) for p, q in (line.split() for line in c.call("ps", "-axo", "pid=,ppid=").splitlines())}
    tree = [int(row["pane_pid"])]
    for pid in tree:
        tree.extend(k for k, v in parents.items() if v == pid)
    rpc = row.get("pi_rpc") or {}
    return dict(endpoint=endpoint, pane=row["pane_id"], tree=tree, socket=rpc.get("socket"))


def exited(c, s):
    witness = str(os.getpid())
    left = c.call("ps", "-p", ",".join([witness, *map(str, s["tree"])]), "-o", "pid=", check=False)
    return left.split() == [witness] and not (s["socket"] and Path(s["socket"]).exists())


def links(path):
    data = json.loads(path.read_text())
    return {link["id"]: f'{link["status"]} {link["message"]}' for link in data["links"]}


def observe(c, n):
    """Everything the field reported, gathered before any verdict so one run shows all of it."""
    w = seat(c, "top", "worker-a")
    s = seat(c, "sub-team", "sub-echo")
    owner = team(c, "sub-team")
    c.report["sub_receiver"] = {k: (owner.get("leader_receiver") or {}).get(k) for k in
                                ("mode", "status", "provider", "pane_id", "tmux_socket", "host")}
    c.report["worker_a_pane"] = f'{w["pane"]}@{w["endpoint"].name}'
    for name, key in (("driver", "sub-team"), ("top", "top")):
        (c.root / f"doctor.{name}.json").write_text(c.call(*n.cli("doctor", "--team", key), check=False))
    status = json.loads(c.call(*n.cli("status", "--team", "sub-team")))
    c.report["sub_status"] = [(r.get("agent_id") or r.get("name"), r.get("runtime_status")) for r in status["nodes"]]
    inbox = json.loads(c.call(*n.cli("inbox", "leader", "--team", "sub-team", "-n", "10")))
    record = next((m for m in inbox["messages"] if m["content"] == n.reply), {})
    c.report["sub_leader_inbox"] = {k: v for k, v in record.items() if k != "content"}
    log = [line.split("\t") for line in (c.root / "op").read_text().splitlines()]
    c.report["audit_lines"] = len(log)
    c.report["relay_pane_input"] = sorted({op for op, sock, target in log
                                           if op not in ("display-message", "list-panes", "capture-pane")
                                           and Path(sock or "/").name == w["endpoint"].name
                                           and target.endswith(w["pane"])})
    screen = c.tmux("capture-pane", "-p", "-J", "-S", "-400", "-t", w["pane"], endpoint=w["endpoint"], check=False)
    c.report["relay_pane_raw_text"] = "Team Agent message from sub-echo" in screen or n.reply in screen
    c.report["relay_pane_lines"] = [x for x in screen.splitlines() if "Team Agent" in x or n.reply in x][-4:]
    for name in ("driver", "worker", "top"):
        read_doctor(c, name)
    return w, s


def read_doctor(c, name):
    path = c.root / f"doctor.{name}.json"
    c.report[f"doctor_{name}"] = links(path) if path.exists() and path.read_text().strip() else None


def verdicts(c, n, w):
    r = c.report
    bad = []
    relay = f'leader {w["pane"]}@{w["endpoint"]} reachable'
    for name in ("driver", "parent", "worker"):
        d = r[f"doctor_{name}"] or {}
        l6, l3, l5 = d.get("L6", "missing"), d.get("L3", "missing"), d.get("L5", "missing")
        if not l6.startswith("PASS") or "unbound" in l6 or "no tmux pane" in l6 or relay in l6:
            bad.append(f"(a) {name} L6 {l6}")
        if not l3.startswith("PASS 1/1 running (sub-echo)"):
            bad.append(f"(b) {name} L3 {l3}")
        if not l5.startswith("PASS 1 routes:"):
            bad.append(f"(b) {name} L5 {l5}")
    reply = n.texts.get("replySub", {})
    if not (reply.get("live") and reply.get("delivery") == "native" and reply.get("route") == "pi_rpc"):
        bad.append("(c) reply delivery " + json.dumps({k: reply.get(k) for k in (
            "status", "live", "delivery", "route", "submission", "pane_id", "delivery_error")}))
    if r["pushed_ms"] is None:
        bad.append(f"(c) no worker-a turn carried {n.reply} within {PUSH_WAIT}s; inbox "
                   + json.dumps({k: r["sub_leader_inbox"].get(k) for k in ("rescue", "rescue_detail", "submission")}))
    if r["relay_pane_input"] or r["relay_pane_raw_text"]:
        bad.append(f'(c) raw terminal fallback into relay {r["worker_a_pane"]}: ops={r["relay_pane_input"]} '
                   f'raw_text={r["relay_pane_raw_text"]}')
    return bad


def stop_clean(row):
    return row["ok"] and all(step["ok"] and step.get("session_closed") and not step.get("probe_degraded")
                             and step.get("residuals") == {"owned_files": [], "processes": [], "sessions": []}
                             for step in row["steps"])


def run(c):
    require(c.report["version"] == "1.8.0" and not any(c.work.iterdir()), "not an empty Pi 1.8.0 fixture")
    prepare(c)
    audit(c)
    n = Nested(c)
    c.tmux("new-session", "-d", "-x", "154", "-y", "42", "-s", "leader",
           "team-agent", "pi", "--", "--model", "m35/m35-chat")
    c.wait(lambda: "• leader" in n.screen(), "TUI leader prompt")
    n.type(n.boot)
    n.wait("result:sendA", 90)
    n.wait("result:replySub", 90)
    sent = n.seen["result:replySub"]["at_ns"]
    try:
        n.wait("pushed", PUSH_WAIT)
    except TimeoutError:
        pass
    n.wait("result:doctorW", 60)
    pushed = n.seen.get("pushed")
    c.report["pushed_ms"] = pushed and round((pushed["at_ns"] - sent) / 1e6)
    c.report["pushed_text"] = n.texts.get("pushed")
    c.report["reply_receipt"] = {k: n.texts["replySub"].get(k) for k in (
        "ok", "status", "stored", "live", "delivery", "route", "submission", "disposition",
        "pane_id", "delivery_error", "rescue", "rescue_detail")}
    worker, sub = observe(c, n)

    # (d) Teardown through the same real tools: the parent runs doctor from its own pane (as in
    # the field) and tells worker-a to stop its sub-team; worker-a reports; the leader stops top.
    n.type(n.teardown)
    n.wait("result:teardown", 60)
    read_doctor(c, "parent")
    failures = verdicts(c, n, worker)
    n.wait("result:stopTop", 120)
    c.wait(lambda: "STOPPED" in n.screen(), "leader stop confirmation")
    after = c.root / "doctor.after.json"
    after.write_text(c.call(*n.cli("doctor", "--team", "sub-team"), check=False))
    c.report["doctor_after_stop"] = links(after)
    stops = {name: stop_clean(n.receipt(name)) for name in ("stopSub", "stopTop")}
    c.report["stops"] = stops
    try:
        c.wait(lambda: exited(c, worker) and exited(c, sub), "worker relays or RPC sockets survived stop")
    except TimeoutError as error:
        failures.append("(d) " + str(error))
    if not all(stops.values()):
        failures.append(f"(d) unclean stop receipts {stops}")
    c.tmux("send-keys", "-t", "leader", "C-d")

    def closed():
        for path in (c.socket, worker["endpoint"]):
            with socket.socket(socket.AF_UNIX) as probe:
                if probe.connect_ex(str(path)) not in (errno.ECONNREFUSED, errno.ENOENT):
                    return False
        return True
    c.wait(closed, "tmux listener survived leader exit")
    c.report["host_closed"] = True
    c.report["failures"] = failures
    require(not failures, "M40 nested RPC contract: " + " | ".join(failures))
