"""Offline Claude Code stops while a stopped team still records a PID that the system reused (M74).

Field case (2026-12-28): stopping a finished seat was refused with "protected carrier". The PID in the
refusal came from a team shut down in September. The system had since given that number to the seat's
own tool server, or to its pane process.

Teams, panes, Claude clients, tool servers and stops are real; only the model endpoint is scripted. Which
PID the system hands out next cannot be chosen, so once team archive is stopped, the case writes that one
number into its row. "preboot" rows also get the September shape: no birth, spawned before the last boot.
"birth" rows keep the real birth of the process they once described.

An error starting with "product: " is a product result. One starting with "fixture: " proves nothing.
"""
import datetime
import errno
import fcntl
import json
from pathlib import Path
import re
import shlex
import shutil
import socket
import subprocess
import sys
import time

from core import checked_base, require
from wire import Reply


NATIVE = "claude"
MODEL = "claude-sonnet-4-6"
SEND = "mcp__team_orchestrator__send_message"
# case -> (what is stopped, whose PID the archive row names, shape of that row)
CASES = {
    "seat-pane-preboot": ("seat", "pane", "preboot"),
    "seat-mcp-preboot": ("seat", "mcp", "preboot"),
    "seat-mcp-birth": ("seat", "mcp", "birth"),
    "team-mcp-preboot": ("team", "mcp", "preboot"),
    "team-pane-birth": ("team", "pane", "birth"),
    "mixed-live-veto": ("seat", "mcp", "preboot"),
    "no-collision": ("seat", None, None),
}
NO_RESIDUALS = {"owned_files": [], "processes": [], "sessions": []}


def drive():
    """The leader's pane: run each team-agent command handed to it, in order, until told to quit."""
    number = 0
    while True:
        order = Path(f"order{number}.json")
        while not order.exists():
            time.sleep(0.02)
        args = json.loads(order.read_text())
        if not args:
            return
        proc = subprocess.run(["team-agent", *args, "--json"], stdin=subprocess.DEVNULL, capture_output=True, text=True)
        temp = Path("answer.tmp")
        temp.write_text(json.dumps(dict(code=proc.returncode, out=proc.stdout, err=proc.stderr[-800:])))
        temp.rename(f"answer{number}.json")
        number += 1


def processes():
    """pid -> (parent, start time, command). A row without all of them is a process on its way out."""
    table = subprocess.check_output(["ps", "-ww", "-axo", "pid=,ppid=,lstart=,command="], text=True, errors="replace")
    rows = re.findall(r"^ *(\d+) +(\d+) +(\w+ +\w+ +\w+ +[\d:]+ +\d{4}) +(\S.*)$", table, re.M)
    return {int(pid): (int(parent), start, command) for pid, parent, start, command in rows}


def tree(root):
    """The process and all its descendants: pid -> (start time, command)."""
    table, found = processes(), [root]
    for pid in found:
        found.extend(child for child, row in table.items() if row[0] == pid)
    return {pid: table[pid][1:] for pid in found if pid in table}


def living(family):
    table = processes()
    return {pid: row[1] for pid, row in family.items() if pid in table and table[pid][1] == row[0]}


def before_boot():
    """A month before this machine last booted."""
    text = subprocess.check_output(["/usr/sbin/sysctl", "-n", "kern.boottime"], text=True)
    boot = int(text.split("sec = ")[1].split(",")[0])
    return datetime.datetime.fromtimestamp(boot - 30 * 86400, datetime.timezone.utc).isoformat()


class Office:
    def __init__(self, c):
        self.c, self.orders = c, 0
        self.runtime = c.work / ".team/runtime"

    def leader(self, *args, timeout=60):
        """The leader runs team-agent ARGS in its own pane."""
        number, self.orders = self.orders, self.orders + 1
        temp = self.c.work / "order.tmp"
        temp.write_text(json.dumps(args))
        temp.rename(self.c.work / f"order{number}.json")
        if not args:
            return None
        answer = self.c.work / f"answer{number}.json"
        self.c.wait(answer.exists, "fixture: no answer to " + " ".join(args[:3]), timeout)
        raw = json.loads(answer.read_text())
        try:
            data = json.loads(raw["out"])
        except ValueError:
            data = {}
        return dict(code=raw["code"], data=data, step=(data.get("steps") or [{}])[0], text=raw["out"] + raw["err"])

    def fixture(self, *args):
        reply = self.leader(*args)
        require(reply["code"] == 0 and reply["data"].get("ok") is True, f"fixture: {args[:4]}: {reply['text'][-900:]}")
        return reply

    def start(self, seat, team):
        self.fixture("start", seat, "--team", team, "--provider", "claude", "--model", MODEL, "--bypass", "true")
        row = self.seat(team, seat)
        require(row["status"] == "running" and row["pane_pid"] and row["pane_birth_identity"], f"fixture: {seat} row")
        return row

    def teams(self):
        return json.loads((self.runtime / "state.json").read_text())["teams"]

    def seat(self, team, seat):
        return self.teams()[team]["agents"][seat]

    def edit_archive(self, change):
        """Change only the rows of the stopped team, under the lock every state writer takes."""
        with (self.runtime / "state-save.lock").open("a+") as lock:
            end = time.monotonic() + 5
            while True:
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    require(time.monotonic() < end, "fixture: state lock")
                    time.sleep(0.01)
            path = self.runtime / "state.json"
            state = json.loads(path.read_text())
            require(state["teams"]["archive"]["status"] == "shutdown" and state["active_team_key"] != "archive",
                    "fixture: team archive is not a stopped, inactive team")
            change(state["teams"]["archive"]["agents"])
            temp = self.runtime / "m74.tmp"
            temp.write_text(json.dumps(state))
            temp.rename(path)

    def panes(self):
        endpoint = self.teams()["today"]["tmux_socket"]
        return self.c.tmux("list-panes", "-a", "-F", "#{pane_id}", endpoint=endpoint).split()

    def server(self, seat, team):
        """(pid, birth) of a seat's tool server, as that server recorded them when it started."""
        for line in (self.c.work / ".team/logs/events.jsonl").read_text().splitlines():
            event = json.loads(line)
            if (event.get("event"), event.get("agent_id"), event.get("owner_team_id")) == ("mcp.server_started", seat, team):
                return event["pid"], event["birth_identity"]
        return None


def prepare(c):
    config = c.root / "h/.claude"
    config.mkdir()
    # Worker launches drop CLAUDE_CODE_TMPDIR from the environment; settings and wrapper keep it in the sandbox.
    extra = dict(CLAUDE_CODE_TMPDIR=c.env["TMPDIR"], CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1",
                 ENABLE_TOOL_SEARCH="false")
    c.env.update(extra, CLAUDE_CONFIG_DIR=str(config), ANTHROPIC_BASE_URL=checked_base(c.base, c.port),
                 ANTHROPIC_AUTH_TOKEN="m35-fixture-only", DISABLE_AUTOUPDATER="1", DISABLE_TELEMETRY="1", DISABLE_ERROR_REPORTING="1")
    (config / ".claude.json").write_text(json.dumps(dict(
        hasCompletedOnboarding=True, projects={str(c.work): {"hasTrustDialogAccepted": True}})))
    (config / "settings.json").write_text(json.dumps(dict(env=extra, skipDangerousModePermissionPrompt=True)))
    real = shutil.which("claude", path=c.env["PATH"])
    wrapper = c.root / "bin/claude"
    wrapper.write_text(f'#!/bin/sh\nexport CLAUDE_CODE_TMPDIR={shlex.quote(c.env["TMPDIR"])}\nexec {shlex.quote(real)} "$@"\n')
    wrapper.chmod(0o555)


def round_trip(c, office):
    """One task to the worker and one native tool reply to the leader."""
    task, answer = "TASK" + c.token, "ANSWER" + c.token
    steps = c.report["model_steps"] = []

    def script(request):
        content = request["body"]["messages"][-1]["content"]
        for block in content if isinstance(content, list) else []:
            if block["type"] == "tool_result" and block["tool_use_id"] == "toolu_reply":
                steps.append("refused" if block.get("is_error") else "replied")
                return Reply(text="DONE")
        if task in json.dumps(content):
            steps.append("task")
            return Reply(tool=SEND, args={"to": "leader", "content": answer}, call_id="toolu_reply")
        return Reply(text="OK")

    c.wire.script = script
    sent = office.fixture("send", "--detail", "worker", task, "--team", "today")
    require(sent["data"].get("delivery") == "physical", "fixture: the task was not delivered live")
    c.wait(lambda: len(steps) >= 2, "fixture: the worker did not answer", 40)
    require(steps == ["task", "replied"], f"fixture: model steps {steps}")
    inbox = office.leader("inbox", "leader", "-n", "5", "--team", "today")["data"].get("messages", [])
    require([(m["sender"], m["content"]) for m in inbox] == [("worker", answer)], "fixture: leader inbox")


def verdict(c, office, before):
    """Run the stop under test and list everything about it that breaks the contract."""
    scope, _, _ = CASES[c.scenario]
    veto, worker, mate = c.scenario == "mixed-live-veto", before["worker"], before["mate"]
    target = ("worker", "--team", "today") if scope == "seat" else ("--team", "today")
    began = time.monotonic()
    stop = office.leader("stop", *target)
    step, bad = stop["step"], []
    keep = ("action", "agent", "ok", "error", "status", "handler_phase", "session_closed", "residuals", "spared_sessions")
    c.report["stop"] = dict(code=stop["code"], ok=stop["data"].get("ok"), status=stop["data"].get("status"),
                            ms=round((time.monotonic() - began) * 1000), step={k: step[k] for k in keep if k in step})

    def expect(condition, message):
        if not condition:
            bad.append(message)

    def gone(family):
        try:
            c.wait(lambda: not living(family), "", 8 if stop["code"] == 0 else 1)
        except TimeoutError:
            pass
        return living(family)

    if veto:
        time.sleep(1)
        expect(stop["code"] != 0 and stop["data"].get("ok") is False, "a stop vetoed by an exact live claim did not fail")
        expect(f"cannot retire pane {worker['row']['pane_id']}: protected carrier; pid={before['pid']};" in str(step.get("error"))
               and "recorded birth matches" in str(step.get("error")), "the refusal does not rest on the exact live claim")
        expect(living(worker["tree"]).keys() == worker["tree"].keys(), "a protected process was signalled")
        expect(worker["row"]["pane_id"] in office.panes(), "the protected pane was closed")
        expect(office.seat("today", "worker") == worker["row"], "a refused stop changed the worker's row")
    else:
        expect(stop["code"] == 0 and stop["data"].get("ok") is True and step.get("ok") is True and not step.get("error"),
               f"stop exited {stop['code']}: {step.get('error') or step.get('handler_phase') or stop['text'][-300:]}")
        left = gone(worker["tree"])
        expect(not left, f"{len(left)} of {len(worker['tree'])} worker processes survived")
        expect(worker["row"]["pane_id"] not in office.panes(), "the worker's pane survived")
        expect(office.seat("today", "worker")["status"] == "stopped", "the worker is not recorded as stopped")
    if scope == "team":
        expect(step.get("session_closed") is True and step.get("residuals") == NO_RESIDUALS, "the team stop is not clean")
        expect(not gone(mate["tree"]), "the teammate's processes survived a team stop")
        expect(office.teams()["today"].get("status") == "shutdown", "the team is not recorded as shut down")
    # Whatever the outcome, history and everyone outside the stop stay as they were.
    others = [("beside", "neighbour", before["neighbour"])] + ([("today", "mate", mate)] if scope == "seat" else [])
    for team, seat, was in others:
        row = office.seat(team, seat)
        same = all(row.get(k) == was["row"][k] for k in ("status", "pane_id", "pane_pid", "pane_birth_identity", "spawned_at"))
        expect(same and living(was["tree"]).keys() == was["tree"].keys(), f"{seat} of team {team} was disturbed")
    expect(office.teams()["archive"] == before["archive"], "the stopped team's record changed")
    c.report["alive_after_stop"] = {seat: f"{len(living(before[seat]['tree']))}/{len(before[seat]['tree'])}"
                                    for seat in ("worker", "mate", "neighbour")}
    return bad


def run(c):
    require(c.scenario in CASES, "fixture: unknown carrier case")
    _, whose, shape = CASES[c.scenario]
    veto = c.scenario == "mixed-live-veto"
    prepare(c)
    office = Office(c)
    c.tmux("new-session", "-d", "-x", "154", "-y", "42", "-s", "leader", sys.executable, "-BsES", __file__)
    c.wire.script = lambda request: Reply(text="OK")

    # Team archive did its work and was stopped as a whole, which keeps its PIDs on record.
    archived = ["former", "keeper"] if veto else ["former"]
    old = {seat: tree(office.start(seat, "archive")["pane_pid"]) for seat in archived}
    office.fixture("stop", "--team", "archive")
    c.wait(lambda: not any(living(family) for family in old.values()), "fixture: team archive is still running", 8)
    history = office.teams()["archive"]
    require(history["status"] == "shutdown", "fixture: team archive is not recorded as shut down")
    for seat in archived:
        row = history["agents"][seat]
        require(row["status"] == "stopped" and row["pane_pid"] and row["pane_birth_identity"], f"fixture: {seat} history")

    # Team today has a worker and a teammate; team beside is somebody else's.
    seats = dict(worker="today", mate="today", neighbour="beside")
    for seat, team in seats.items():
        office.start(seat, team)
    round_trip(c, office)
    before = {}
    for seat, team in seats.items():
        pid, birth = c.wait(lambda: office.server(seat, team), f"fixture: no tool server for {seat}", 20)
        # Claude runs short-lived helpers while it settles; only compare processes that stay.
        time.sleep(0.5)
        row = office.seat(team, seat)
        family = living(tree(row["pane_pid"]))
        family = {p: r for p, r in tree(row["pane_pid"]).items() if p in family}
        require(pid in family and pid != row["pane_pid"] and " mcp-server" in family[pid][1], f"fixture: {seat} tool server")
        require(any("--append-system-prompt" in r[1] for r in family.values()), f"fixture: {seat} has no Claude client")
        before[seat] = dict(row=row, tree=family, mcp=(pid, birth))
    require(before["worker"]["row"]["effective_approval_policy"]["enabled"] is True, "fixture: bypass is off")

    if whose:
        row = before["worker"]["row"]
        pid, birth = before["worker"]["mcp"] if whose == "mcp" else (row["pane_pid"], row["pane_birth_identity"])
        before["pid"] = pid

        def recycle(agents):
            former = agents["former"]
            require(former["pane_birth_identity"] != birth, "fixture: the old process is still the same one")
            former["pane_pid"] = pid
            if shape == "preboot":
                del former["pane_birth_identity"]
                former["spawned_at"] = before_boot()
            if veto:
                agents["keeper"].update(pane_pid=pid, pane_birth_identity=birth,
                                        spawned_at=datetime.datetime.now(datetime.timezone.utc).isoformat())

        office.edit_archive(recycle)
        c.report["collision"] = {seat: {k: row.get(k, "missing") for k in ("status", "pane_pid", "pane_birth_identity", "spawned_at")}
                                 for seat, row in office.teams()["archive"]["agents"].items()}
    before["archive"] = office.teams()["archive"]
    failures = c.report["failures"] = verdict(c, office, before)

    # Take the collision away again, so that a failed stop is still cleaned up by an ordinary one.
    office.edit_archive(lambda agents: agents.update(history["agents"]))
    stops = c.report["teardown"] = {}
    for team in ("today", "beside"):
        if office.teams()[team].get("status") == "shutdown":
            continue
        step = office.fixture("stop", "--team", team)["step"]
        stops[team] = {k: step.get(k) for k in ("ok", "session_closed", "residuals")}
        require(step["ok"] and step["session_closed"] and step["residuals"] == NO_RESIDUALS, "fixture: teardown of " + team)
    for seat in seats:
        c.wait(lambda: not living(before[seat]["tree"]), f"fixture: {seat} survived teardown", 8)
    office.leader()

    def closed(endpoint):
        with socket.socket(socket.AF_UNIX) as client:
            return client.connect_ex(str(endpoint)) in (errno.ECONNREFUSED, errno.ENOENT)

    c.wait(lambda: all(closed(s) for s in [c.socket, *(c.root / "t").glob("tmux-*/*")]), "fixture: tmux sockets survived", 8)
    require(not failures, "product: " + "; ".join(failures))


if __name__ == "__main__":
    drive()
