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
    never certifying worker-a's relay pane while the receiver is a terminal (direct_tmux) one;
(b) sub-team doctor L3 `1/1 running (sub-echo)` and L5 `1 routes` while sub-echo runs;
(c) sub-echo's reply is a native pi_rpc delivery and a new model turn of worker-a without
    any inbox call, and no raw paste/keys reach worker-a's relay pane;
(d) both teams stop cleanly and the fixture closes without forced cleanup.
The binding must also follow both lifetimes, each reply again a native push into worker-a's
current conversation: in case `restart` worker-a stops and restarts sub-echo (r1); in case
`reclaim` the leader restarts worker-a (new relay generation, same session), doctor L6 must fail
on the stale binding, and the repair doctor names (`claim-leader --confirm` from worker-a)
must restore it (r2). On c6bd5d48 and f2c7409d alike r2 is refused `caller_not_leader_shaped`,
after which worker-a can neither send to nor stop its own sub-team.
M41 F2 (case `hints`): the sub-team's leader borrows worker-a's relay, and `structured attach` refuses
a borrowed channel, so neither `locate` nor `leaders` may advertise an attach for it; worker-a's own
`pi_rpc_attach` stays listed.
"""
import errno
import json
import os
import shlex
import socket
import subprocess
import time
from pathlib import Path

from core import require
from pi import prepare
from pi_rpc import ARGS, MCP, RELAY, audit, users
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
        self.resub, self.reclaim = "RESTARTSUB" + t, "RECLAIM" + t
        self.rounds = [("", self.ping, self.reply), ("B", "PINGB" + t, "REPLYB" + t),
                       ("C", "PINGC" + t, "REPLYC" + t)]
        self.seen, self.texts = {}, {}
        self.sub_args = ARGS if c.scenario == "rpc" else ["--offline", "--no-skills"]
        c.report.update(campaign=t, sub_rpc=c.scenario == "rpc")
        c.wire.script = self.script

    def cli(self, *args):
        return ["team-agent", *args, "--workspace", str(self.c.work), "--json"]

    def bash(self, step, line):
        return Reply(tool="bash", args={"command": line}, call_id=step)

    def start(self, seat, team, role, args, out=""):
        return (RELAY if args is ARGS else "") + shlex.join(self.cli("start", seat, "--team", team, "--provider", "pi", "--model",
                                   "m35/m35-chat", "--bypass", "true", "--role", role,
                                   "--cli-args", json.dumps(args))) + f" > ../{seat}.start{out}.json"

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
        for _, _, reply in self.rounds if who == "worker-a" else ():
            pushed = [x for x in turns if reply in x]
            if pushed and "pushed:" + reply not in self.seen:
                self.seen["pushed:" + reply] = request
                self.texts["pushed:" + reply] = pushed[0]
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
        if who == "leader" and text == "CONTROL_" + self.resub:
            return self.bash("ctlResub", self.send("sendResub", "worker-a", "top", self.resub))
        if who == "leader" and text == "CONTROL_" + self.reclaim:
            restart = shlex.join(self.cli("agent", "restart", "worker-a", "--session", "preserve", "--team", "top"))
            return self.bash("ctlReclaim", f"{restart} > ../restartA.json && {{ {self.doctor('stale')}; }} && "
                             "cp .team/runtime/state.json ../state.stale.json && "
                             + self.send("sendReclaim", "worker-a", "top", self.reclaim))
        if who == "worker-a" and text == heading + "leader:\n\n" + self.resub:
            return self.bash("restartSub", self.stop("stopSub1", "sub-team") + " && "
                             + self.start("sub-echo", "sub-team", self.role_s, self.sub_args, "2") + " && "
                             + self.send("sendSubB", "sub-echo", "sub-team", self.rounds[1][1]))
        if who == "worker-a" and text == heading + "leader:\n\n" + self.reclaim:
            # Exactly the repair doctor names for the stale binding.
            claim = shlex.join(self.cli("claim-leader", "--team", "sub-team", "--confirm"))
            return self.bash("reclaim", f"{claim} > ../claim.json; "
                             + self.send("sendSubC", "sub-echo", "sub-team", self.rounds[2][1]))
        if who == "worker-a" and any(reply in text for _, _, reply in self.rounds):
            return Reply(text="GOT")
        for suffix, ping, reply in self.rounds:
            if who == "sub-echo" and text.startswith(heading) and text.endswith(ping):
                self.once("sub-echo:" + ping, None)
                self.texts["sub-echo" + suffix] = text
                return Reply(tool=MCP[0], args={"to": "leader", "content": reply}, call_id="replySub" + suffix)
        raise RuntimeError(f"unexpected {who} user message")

    def after(self, who, step, content):
        expected = {"startA": "leader", "sendA": "leader", "teardown": "leader", "stopTop": "leader",
                    "startSub": "worker-a", "sendSub": "worker-a", "doctorW": "worker-a",
                    "stopSub": "worker-a", "replyStop": "worker-a", "replySub": "sub-echo",
                    "ctlResub": "leader", "ctlReclaim": "leader", "restartSub": "worker-a",
                    "reclaim": "worker-a", "replySubB": "sub-echo", "replySubC": "sub-echo"}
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
        if step.startswith("replySub") or step == "replyStop":
            self.texts[step] = json.loads(content)
        return Reply(text="STOPPED" if step == "stopTop" else
                     "WAITING" if step in ("doctorW", "restartSub", "reclaim") else "DONE")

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
                                ("mode", "status", "provider", "pane_id", "tmux_socket", "host", "nested_worker")}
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
    c.report["relay_pane_input"], c.report["relay_pane_raw_text"], c.report["relay_pane_lines"] = relay_input(c, w)
    for name in ("driver", "worker", "top"):
        read_doctor(c, name)
    return w, s


def relay_input(c, w):
    """Business tmux input aimed at worker-a's relay pane, and any raw team text on its screen."""
    log = [line.split("\t") for line in (c.root / "op").read_text().splitlines()]
    ops = sorted({op for op, sock, target in log if op not in ("display-message", "list-panes", "capture-pane")
                  and Path(sock or "/").name == w["endpoint"].name and target.endswith(w["pane"])})
    screen = c.tmux("capture-pane", "-p", "-J", "-S", "-400", "-t", w["pane"], endpoint=w["endpoint"], check=False)
    lines = [x for x in screen.splitlines() if "Team Agent" in x or "REPLY" in x]
    return ops, "Team Agent message from sub-echo" in screen or "REPLY" in screen, lines[-4:]


def native(row):
    return bool(row.get("live") and row.get("delivery") == "native" and row.get("route") == "pi_rpc")


def read_doctor(c, name):
    path = c.root / f"doctor.{name}.json"
    c.report[f"doctor_{name}"] = links(path) if path.exists() and path.read_text().strip() else None


def verdicts(c, n, w):
    r = c.report
    bad = []
    # Naming the relay pane is a false PASS only while the receiver is a terminal one.
    relay = f'leader {w["pane"]}@{w["endpoint"]} reachable' if r["sub_receiver"]["mode"] == "direct_tmux" else None
    for name in ("driver", "parent", "worker"):
        d = r.get(f"doctor_{name}") or {}
        l6, l3, l5 = d.get("L6", "missing"), d.get("L3", "missing"), d.get("L5", "missing")
        if not l6.startswith("PASS") or "unbound" in l6 or "no tmux pane" in l6 or relay and relay in l6:
            bad.append(f"(a) {name} L6 {l6}")
        if not l3.startswith("PASS 1/1 running (sub-echo)"):
            bad.append(f"(b) {name} L3 {l3}")
        if not l5.startswith("PASS 1 routes:"):
            bad.append(f"(b) {name} L5 {l5}")
    reply = n.texts.get("replySub", {})
    if not native(reply):
        bad.append("(c) reply delivery " + json.dumps({k: reply.get(k) for k in (
            "status", "live", "delivery", "route", "submission", "pane_id", "delivery_error")}))
    if r["pushed_ms"] is None:
        bad.append(f"(c) no worker-a turn carried {n.reply} within {PUSH_WAIT}s; inbox "
                   + json.dumps({k: r["sub_leader_inbox"].get(k) for k in ("rescue", "rescue_detail", "submission")}))
    if r["relay_pane_input"] or r["relay_pane_raw_text"]:
        bad.append(f'(c) raw terminal fallback into relay {r["worker_a_pane"]}: ops={r["relay_pane_input"]} '
                   f'raw_text={r["relay_pane_raw_text"]}')
    return bad


def restarts(c, n):
    """r1: worker-a restarts its sub-team. r2: the leader restarts worker-a, which then reclaims."""
    bad, r = [], c.report
    for step, control, wait in (("r1", "CONTROL_" + n.resub, "restartSub"),
                                ("r2", "CONTROL_" + n.reclaim, "reclaim")):
        if step != {"restart": "r1", "reclaim": "r2"}[c.scenario]:
            continue
        n.type(control)
        n.wait("result:" + wait, 120)
        suffix, _, reply = n.rounds[1 if step == "r1" else 2]
        try:
            n.wait("result:replySub" + suffix, 60)
            n.wait("pushed:" + reply, PUSH_WAIT)
        except TimeoutError as error:
            bad.append(f"({step}) {error}")
        receipt = n.texts.get("replySub" + suffix, {})
        r[step] = {"reply": {k: receipt.get(k) for k in ("status", "live", "delivery", "route", "submission", "pane_id")},
                   "pushed": "pushed:" + reply in n.seen}
        if step == "r1":
            r[step]["start"] = {k: n.receipt("sub-echo.start2")["steps"][0].get(k) for k in ("ok", "status", "leader_bind_ok")}
        else:
            read_doctor(c, "stale")
            teams = n.receipt("state.stale")["teams"]
            # Stale = the child still names the pre-restart relay generation of worker-a.
            stale = (teams["sub-team"].get("leader_receiver") or {}).get("pi_rpc") != teams["top"]["agents"]["worker-a"].get("pi_rpc")
            r[step].update(restart=n.receipt("restartA").get("ok"), stale=stale,
                           stale_L6=(r["doctor_stale"] or {}).get("L6"),
                           claim={k: v for k, v in n.receipt("claim").items() if k in ("ok", "status", "error", "reason")},
                           fix=json.loads((c.root / "doctor.stale.json").read_text()).get("next_action"),
                           send={k: n.receipt("sendSubC").get(k) for k in ("ok", "status", "live", "delivery", "route",
                                                                           "submission", "error", "delivery_error")})
            if stale and (r[step]["stale_L6"] or "PASS").startswith("PASS"):
                bad.append(f"(r2) doctor L6 passed a stale binding: {r[step]['stale_L6']}")
        if not (native(receipt) and r[step]["pushed"]):
            bad.append(f"({step}) reply not pushed natively: {r[step]}")
        w = seat(c, "top", "worker-a")
        ops, raw, lines = relay_input(c, w)
        if ops or raw:
            bad.append(f"({step}) raw terminal input into relay {w['pane']}: ops={ops} lines={lines}")
    return bad


def hints(c, n):
    """M41 F2: only the owner of a channel may advertise attaching to it."""
    bad = []
    locate = json.loads(c.call(*n.cli("locate")))
    by = {(e.get("team"), e.get("agent")): e for e in locate["endpoints"]}
    child = by.get(("sub-team", "leader"))
    c.report["hint_locate"] = child
    if child is None:
        bad.append("(hints) locate lists no live sub-team leader")
    elif child.get("attach") or child.get("pi_rpc_attach"):
        bad.append(f"(hints) locate advertises {child.get('attach') or child.get('pi_rpc_attach')}")
    if "pi-rpc attach" not in str(by.get(("top", "worker-a"), {}).get("pi_rpc_attach")):
        bad.append("(hints control) locate lost worker-a's own pi_rpc_attach")
    rows = json.loads(c.call("team-agent", "leaders", "--workspace", str(c.work), "--json"))["leaders"]
    row = next((r for r in rows if r.get("team_key") == "sub-team"), {})
    c.report["hint_leaders"] = {k: row.get(k) for k in ("status", "attach_command")}
    if row.get("attach_command"):
        bad.append(f"(hints) {row.get('status')} leaders row advertises {row['attach_command']}")
    try:
        attach = subprocess.run(["team-agent", "structured", "attach", "leader", "--team", "sub-team",
                                 "--workspace", str(c.work)], env=c.env, cwd=c.work, stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=10).returncode
    except subprocess.TimeoutExpired:
        attach = 0
    require(attach != 0, "guard: a borrowed child channel accepted a standalone attach")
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
        n.wait("pushed:" + n.reply, PUSH_WAIT)
    except TimeoutError:
        pass
    n.wait("result:doctorW", 60)
    pushed = n.seen.get("pushed:" + n.reply)
    c.report["pushed_ms"] = pushed and round((pushed["at_ns"] - sent) / 1e6)
    c.report["pushed_text"] = n.texts.get("pushed:" + n.reply)
    c.report["reply_receipt"] = {k: n.texts["replySub"].get(k) for k in (
        "ok", "status", "stored", "live", "delivery", "route", "submission", "disposition",
        "pane_id", "delivery_error", "rescue", "rescue_detail")}
    worker, sub = observe(c, n)
    # The parent's own doctor runs during teardown below; judge it there.
    failures = [x for x in verdicts(c, n, worker) if not x[4:].startswith("parent")]
    if c.scenario == "hints":
        failures += hints(c, n)
    if c.scenario in ("restart", "reclaim"):
        failures += restarts(c, n)
        worker, sub = seat(c, "top", "worker-a"), seat(c, "sub-team", "sub-echo")

    # (d) Teardown through the same real tools: the parent runs doctor from its own pane (as in
    # the field) and tells worker-a to stop its sub-team; worker-a reports; the leader stops top.
    n.type(n.teardown)
    n.wait("result:teardown", 60)
    read_doctor(c, "parent")
    failures += [x for x in verdicts(c, n, worker) if x[4:].startswith("parent")]
    n.wait("result:stopTop", 120)
    c.wait(lambda: "STOPPED" in n.screen(), "leader stop confirmation")
    after = c.root / "doctor.after.json"
    after.write_text(c.call(*n.cli("doctor", "--team", "sub-team"), check=False))
    c.report["doctor_after_stop"] = links(after)
    stops = {name: stop_clean(n.receipt(name)) for name in ("stopSub", "stopTop")}
    c.report["stops"] = stops
    c.report["stop_errors"] = {name: n.receipt(name).get("error") for name, ok in stops.items() if not ok}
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
