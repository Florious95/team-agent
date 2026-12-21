"""M41 F1: a tmux-hosted structured leader renews its own lease. Imported only by the sandbox driver.

`team-agent codex --mode app-server --host tmux` (or `pi --mode rpc --host tmux`) keeps the relay in
a leader pane; the driver holds the launcher's stdio as the GUI and the real leader runs every
command from its own shell. Each same-pane renewal must keep the launched binding:
- `*-attached`: `claim-leader` while the receiver is attached;
- `*-retained`: `claim-leader` after the receiver is released and the owner retained, exactly as a
  clean stop commits it (a member-less team cannot be stopped, so the case commits that state);
- `*-start`: the field path. `start echo` (a Pi TUI worker) and `restart` auto-attach their caller
  (attached), `stop` releases the receiver, and reopening the stopped seat reclaims it (retained).
Contract per renewal: (a) it reports success with no refusal event; (b) `team_owner.provider ==
leader_receiver.provider` == the launched provider, the structured marker is unchanged and Codex
gains no `pi_rpc_mode`; then (c) an operator `send leader` is a native push on the provider's own
route and opens a new leader turn. Codex is the subject; Pi is the green control.
Before any renewal the owned leader must advertise its own attach command (`locate`, and for Pi
the LIVE `leaders` row): the non-nested control for F2.
"""
import fcntl
import json
import shlex
import subprocess

import appserver as A
import pi_rpc as P
import structured as S
from core import require
from wire import Reply

ROUTE = {"codex": "codex_app_server", "pi": "pi_rpc"}
MARKER = {"codex": "codex_app_server", "pi": "pi_rpc"}
REFUSED = ("leader_receiver.claim_refused", "leader_receiver.rebind_required")


class Lead:
    def __init__(self, c, provider):
        self.c, self.provider, self.t = c, provider, c.token
        self.role, self.calls, self.seen = "ROLE" + c.token, {}, {}
        c.wire.script = self.script

    def script(self, request):
        b = request["body"]
        if self.provider == "codex":
            last = b["input"][-1]
            if last.get("type") == "function_call_output":
                self.seen.setdefault("result:" + last["call_id"], request)
                return Reply(text="DONE")
            users = [A.text_of(x) for x in b["input"] if x.get("role") == "user"]
        else:
            messages = b["messages"]
            last = messages[-1]
            result = messages[-2] if last["role"] == "user" and len(messages) > 1 else last
            if result["role"] == "tool":
                self.seen.setdefault("result:" + result["tool_call_id"], request)
            if last["role"] == "tool":
                return Reply(text="DONE")
            users = P.users(messages)
        text = users[-1] if users else ""
        for marker, (step, line) in self.calls.items():
            if marker in text and "call:" + step not in self.seen:
                self.seen["call:" + step] = request
                if self.provider == "codex":
                    return Reply(tool="exec_command", call_id=step, args=dict(cmd=line, yield_time_ms=60000))
                return Reply(tool="bash", call_id=step, args={"command": line})
        if "PUSH" + self.t in text:
            self.seen.setdefault("pushed", request)
        return Reply(text="ACK")

    def boot(self):
        c = self.c
        self.err = (c.root / "launcher.err").open("w")
        if self.provider == "pi":
            self.front = S.HostClient(c, argv=["pi", "--mode", "rpc", "--host", "tmux"])
            self.front.idle()
            return
        self.host = subprocess.Popen(["team-agent", "codex", "--mode", "app-server", "--host", "tmux",
                                      "--jsonl-envelope"], cwd=c.work, env=c.env, text=True, bufsize=1,
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.err)
        self.frames = S.Envelope(self.host)
        self.gui = A.Client(self.frames)
        c.wait(lambda: self.frames.envelopes, "no opening state snapshot", 60)
        self.tid = self.frames.envelopes[0]["payload"].get("sessionId")
        require(self.tid, "the tmux-hosted Codex binding has no thread")

    def act(self, step, args, timeout=120):
        marker = f"CONTROL_{step}{self.t}"
        self.calls[marker] = (step, shlex.join(args) + f" > ../{step}.json")
        if self.provider == "pi":
            self.front.idle()
            self.front.prompt(marker)
        else:
            queued = self.gui.request("thread/queue/add", dict(threadId=self.tid, clientUserMessageId=step + self.t,
                                                               input=A.text_input(marker)))
            require(queued.get("result", {}).get("queuedSubmission", {}).get("id"), "GUI queue/add refused")
        self.c.wait(lambda: self.seen.get("result:" + step), "leader shell step " + step, timeout)
        try:
            return json.loads((self.c.root / (step + ".json")).read_text())
        except ValueError:
            return {"ok": False, "raw": (self.c.root / (step + ".json")).read_text()[-400:]}

    def close(self):
        if self.provider == "pi":
            self.front.close(slow=True)
        else:
            try:
                self.host.stdin.close()
                self.host.wait(20)
            except (OSError, subprocess.TimeoutExpired):
                self.host.kill()
        self.err.close()


def descendants(c, root):
    parents = [line.split() for line in c.call("ps", "-axo", "pid=,ppid=").splitlines()]
    out = [root]
    for pid in out:
        out.extend(int(p) for p, q in parents if int(q) == pid)
    return out


def release(c):
    """Commit exactly what a clean team stop commits (the shutdown intent of state/repository.rs):
    the receiver is released and its physical anchor stays on the owner. A team without members
    has nothing to stop, so this case releases its own fixture binding directly."""
    file = c.work / ".team/runtime/state.json"
    with (file.parent / "state-save.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        state = json.loads(file.read_text())
        team = state["teams"]["current"]
        for row in [team] + ([state] if state.get("leader_receiver") == team["leader_receiver"] else []):
            for key in ("tmux_socket", "binding_nonce", "pane_pid", "pane_birth_identity"):
                row["team_owner"][key] = row["leader_receiver"][key]
            row["status"], row["leader_receiver"] = "shutdown", None
        tmp = file.with_suffix(".fault")
        tmp.write_text(json.dumps(state))
        tmp.replace(file)


def events(c):
    path = c.work / ".team/logs/events.jsonl"
    return path.read_text().splitlines() if path.exists() else []


def anchor(row, provider):
    """The fields a self-renewal must keep: provider on both records and the native marker."""
    r, o = row.get("leader_receiver") or {}, row.get("team_owner") or {}
    return dict(receiver=r.get("provider"), owner=o.get("provider"), status=r.get("status"),
                marker=r.get(MARKER[provider]), pi_rpc_mode=[r.get("pi_rpc_mode"), o.get("pi_rpc_mode")])


def verdict(c, provider, launched, step, ok, offset, detail):
    """(a) and (b) for one same-pane renewal, against the binding the launcher published."""
    bad = []
    refusals = [json.loads(e).get("event") for e in events(c)[offset:] if any(r in e for r in REFUSED)]
    if not ok or refusals:
        bad.append(f"(a) {step} from the leader pane: ok={ok} refusals={refusals} detail={detail}")
    after = c.report[step + "_binding"] = anchor(P.roster(c), provider)
    if not (after["receiver"] == after["owner"] == provider and after["status"] == "attached"):
        bad.append(f"(b) after {step}: receiver={after['receiver']} owner={after['owner']} "
                   f"status={after['status']} (launched {provider})")
    if after["marker"] != launched["marker"]:
        bad.append(f"(b) {step} changed the {MARKER[provider]} marker")
    if provider == "codex" and any(after["pi_rpc_mode"]):
        bad.append(f"(b) {step} marked a Codex binding pi_rpc_mode: {after['pi_rpc_mode']}")
    return bad


def owned_hints(c, provider):
    """F2 control: a non-nested structured leader still advertises its own attach."""
    bad = []
    locate = json.loads(c.call(*P.command("locate")))
    leader = next((e for e in locate["endpoints"] if e.get("agent") == "leader"), {})
    key = "pi_rpc_attach" if provider == "pi" else "attach"
    if "attach leader" not in str(leader.get(key)):
        bad.append(f"(control) locate leader lacks {key}: {leader}")
    if provider == "pi":
        row = next((r for r in P.leaders(c) if r.get("team_key") == "current"), {})
        if row.get("status") != "LIVE" or "pi-rpc attach" not in str(row.get("attach_command")):
            bad.append(f"(control) LIVE leaders row lacks attach_command: {row}")
    return bad


def run(c):
    provider, branch = c.scenario.split("-")
    P.prepare(c)  # the Pi worker (and the Pi leader) read this fixture model
    if provider == "pi":
        require(c.call("pi", "--version") == "1.8.0", "not Pi 1.8.0")
    else:
        A.configure(c, mcp=False)
        S.approval_free(c)
    lead = Lead(c, provider)
    lead.boot()
    failures, tree = [], descendants(c, int(P.roster(c)["leader_receiver"]["pane_pid"]))
    try:
        launched = anchor(P.roster(c), provider)
        c.report["launched"] = launched
        require(launched["receiver"] == launched["owner"] == provider and launched["status"] == "attached"
                and launched["marker"], f"fixture: launched binding is not {provider}: {launched}")
        failures += owned_hints(c, provider)
        if branch == "retained":
            release(c)
        step = "claim"
        try:
            if branch == "start":
                # The field path. Member start and restart from the leader pane auto-attach their
                # caller (attached); the team stop releases the receiver; reopening the stopped seat
                # reclaims it (retained).
                for step, args in (("start", P.start(lead.role)), ("restart", P.command("restart")),
                                   ("stop", P.command("stop")), ("reopen", P.command("start", "echo"))):
                    offset = len(events(c))
                    receipt = lead.act(step, args)
                    if step == "stop":
                        require(receipt.get("ok") and not P.roster(c).get("leader_receiver"),
                                f"team stop did not release the receiver: {json.dumps(receipt)[:600]}")
                        continue
                    c.report[step] = json.dumps(receipt)[:1500]
                    member = (receipt.get("steps") or [{}])[0]
                    bound = receipt.get("leader_bind_ok", member.get("leader_bind_ok"))
                    failures += verdict(c, provider, launched, step, bound, offset,
                                        receipt.get("leader_bind_reason") or receipt.get("reason"))
            else:
                offset = len(events(c))
                receipt = lead.act(step, P.command("claim-leader"))
                c.report[step] = json.dumps(receipt)[:1500]
                failures += verdict(c, provider, launched, step, receipt.get("ok"), offset,
                                    receipt.get("error") or receipt.get("raw"))
        except (RuntimeError, TimeoutError, OSError) as error:
            if not failures:
                raise
            failures.append(f"(abort) {step}: {error}")
        push = P.team_send(c, "leader", "PUSH" + c.token, "--team", "current")
        c.report["push"] = {k: push.get(k) for k in ("ok", "status", "live", "accepted", "delivery", "route",
                                                     "submission", "delivery_error")}
        if not (push.get("live") and push.get("accepted") and push.get("delivery") == "native"
                and push.get("route") == ROUTE[provider]):
            failures.append(f"(c) push after {step} is not a native {ROUTE[provider]} delivery: {c.report['push']}")
        else:
            try:
                c.wait(lambda: lead.seen.get("pushed"), "pushed turn", 20)
            except TimeoutError:
                failures.append("(c) the accepted push opened no leader turn within 20s")
        c.report["failures"] = failures
        try:
            c.report["teardown_ok"] = bool(lead.act("teardown", P.command("stop")).get("ok"))
        except (RuntimeError, TimeoutError, OSError) as error:
            c.report["teardown_ok"] = str(error)
    finally:
        lead.close()
        # The leader pane outlives a team stop. Close its server and wait for the whole tree.
        for endpoint in (c.root / "t").glob("tmux-*/*"):
            c.tmux("kill-server", endpoint=endpoint, check=False)
        c.wait(lambda: not [p for p in tree if S.alive(c, p)], "leader relay tree survived its server", 30)
    require(not failures, "M41 structured self-renewal: " + " | ".join(failures))
