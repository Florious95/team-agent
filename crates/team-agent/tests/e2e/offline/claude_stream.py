"""Offline Claude Code stream-json worker (M52): a `claude_stream` seat with the real Claude Code.

An operator pane leads the team and runs the public CLI. The seat's Claude reaches the mock only through
its private settings.json: no ANTHROPIC_* variable is in any process environment. The oracles are the
model requests, the CLI receipts, the inbox and the process table, never a screen.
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
import uuid

from core import checked_base, require
from wire import Reply


NATIVE = "claude"
ID = "claude_stream"
MODEL = "claude-sonnet-4-6"
MCP = "mcp__team_orchestrator__"
SEND = MCP + "send_message"
CASES = ("round-trip", "busy", "permission", "bypass", "restart")


def operate():
    """Runs in the operator's pane, which leads the team: one public command at a time."""
    n = 0
    while True:
        n += 1
        ask = Path(f"../op/{n}.ask")
        while not ask.exists():
            time.sleep(0.02)
        args = json.loads(ask.read_text())
        proc = subprocess.run(["team-agent", *args, "--team", "current", "--json"], stdin=subprocess.DEVNULL,
                              capture_output=True, text=True)
        temp = ask.with_suffix(".tmp")
        temp.write_text(json.dumps(dict(code=proc.returncode, out=proc.stdout, err=proc.stderr[-800:])))
        temp.rename(ask.with_suffix(".done"))


class Seat:
    def __init__(self, c):
        self.c = c
        self.count = 0
        self.turns, self.requests, self.replies, self.ended, self.tool_results = [], {}, {}, [], {}
        self.hold, self.writes, self.sessions = {}, {}, set()
        (c.root / "op").mkdir()
        self.prepare()
        c.wire.script = self.script
        c.tmux("new-session", "-d", "-x", "154", "-y", "42", "-s", "leader", sys.executable, "-BsES", __file__)

    def prepare(self):
        c = self.c
        require(not any(k.startswith("ANTHROPIC") for k in c.env), "an ANTHROPIC variable is in the environment")
        config = c.root / "h/.claude"
        config.mkdir()
        # ENABLE_TOOL_SEARCH: advertise the team tools directly instead of behind a search tool.
        env = dict(ANTHROPIC_BASE_URL=checked_base(c.base, c.port), ANTHROPIC_AUTH_TOKEN="m35-fixture-only",
                   CLAUDE_CODE_TMPDIR=c.env["TMPDIR"], CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1",
                   DISABLE_AUTOUPDATER="1", ENABLE_TOOL_SEARCH="false")
        (c.work / ".claude").mkdir()
        self.settings = {config / "settings.json": json.dumps(dict(env=env)).encode(),
                         c.work / ".claude/settings.json": b'{"permissions": {"deny": ["WebFetch"]}}\n'}
        for path, data in self.settings.items():
            path.write_bytes(data)
        real = shutil.which("claude", path=c.env["PATH"])
        wrapper = c.root / "bin/claude"
        # One record per launch: the pid (exec keeps it), any ANTHROPIC_* names, then the arguments.
        wrapper.write_text(f"""#!/bin/sh
log={shlex.quote(str(c.root / "op"))}/launch.$$
{{ echo $$; env | sed -n 's/^\\(ANTHROPIC_[A-Z_]*\\)=.*/\\1/p' | tr '\\n' ' '; echo; printf '%s\\0' "$@"; }} > "$log.tmp"
mv "$log.tmp" "$log"
exec {shlex.quote(real)} "$@"
""")
        wrapper.chmod(0o555)

    def launches(self):
        """Seat launches that went through the user's wrapper, oldest first."""
        found = []
        for path in sorted((self.c.root / "op").glob("launch.*[0-9]"), key=lambda p: p.stat().st_mtime_ns):
            pid, names, argv = path.read_text().split("\n", 2)
            require(not names.strip(), "ANTHROPIC variables reached Claude: " + names)
            argv = argv.split("\0")[:-1]
            if "--input-format" in argv:
                found.append((int(pid), argv))
        return found

    # ---- the mock model

    def script(self, request):
        body = request["body"]
        headers = {k.lower(): v for k, v in request["headers"].items()}
        require(headers["host"] == f"127.0.0.1:{self.c.port}" and request["path"].split("?")[0] == "/v1/messages"
                and "proxy-authorization" not in headers, "off-origin model request")
        tools = [t["name"] for t in body.get("tools", [])]
        last = body["messages"][-1]
        if not tools:
            return Reply(text="Test")  # a title or a summary, not a turn
        require(body["model"] == MODEL and last["role"] == "user" and all(
            tools.count(MCP + name) == 1 for name in ("send_message", "report_result", "get_team_status")),
            "wrong model or missing team tools")
        system = json.dumps(body["system"])
        require("ROLE" + self.c.token in system and "ROLE" + self.c.token not in json.dumps(body["messages"]),
                "the role is not in the system prompt alone")
        self.sessions.add(str(uuid.UUID(headers["x-claude-code-session-id"])))
        blocks = last["content"] if isinstance(last["content"], list) else [dict(type="text", text=last["content"])]
        results = [b for b in blocks if b["type"] == "tool_result"]
        if results:
            block, = results
            step, i = block["tool_use_id"].removeprefix("toolu_").rsplit("_", 1)
            require((step, i) not in self.tool_results, "a tool result came twice")
            self.tool_results[step, i] = block
            if step == "write":
                return self.reply(int(i))
            require(not block.get("is_error"), "the team tool failed")
            self.ended.append(int(i))
            return Reply(text="DONE")
        text = json.dumps([b.get("text") for b in blocks])
        named = [i for i in range(1, 9) if self.task(i) in text]
        require(len(named) == 1, f"a turn carries {len(named)} messages")
        i, = named
        self.turns.append(i)
        self.requests[i] = request
        if i in self.writes:
            return Reply(tool="Write", args={"file_path": str(self.writes[i]), "content": "WRITTEN"},
                         call_id=f"toolu_write_{i}", hold=self.hold.get(i))
        return self.reply(i, self.hold.get(i))

    def reply(self, i, hold=None):
        return Reply(tool=SEND, args={"to": "leader", "content": f"ANSWER{i}{self.c.token}"},
                     call_id=f"toolu_reply_{i}", hold=hold)

    def task(self, i):
        return f"TASK{i}{self.c.token}"

    # ---- the public CLI

    def cli(self, *args, ok=True):
        self.count += 1
        ask = self.c.root / f"op/{self.count}.ask"
        temp = ask.with_suffix(".new")
        temp.write_text(json.dumps(args))
        temp.rename(ask)
        done = ask.with_suffix(".done")
        self.c.wait(done.exists, f"{args[0]} did not return", 90)
        raw = json.loads(done.read_text())
        require(raw["out"].strip(), f"{args[0]} gave no receipt: {raw['err']}")
        data = json.loads(raw["out"])
        require(not ok or (raw["code"] == 0 and data.get("ok") is not False),
                f"{args[0]} exited {raw['code']}: {json.dumps(data)[-700:]} {raw['err']}")
        return data

    def start(self, bypass=False):
        step, = self.cli("start", "echo", "--provider", ID, "--model", MODEL, "--bypass", str(bypass).lower(),
                         "--role", "ROLE" + self.c.token)["steps"]
        require(step["ok"] and step["leader_bind_ok"], "bad start")
        self.c.report["readiness"] = step.get("readiness")
        self.native(1)
        time.sleep(1)
        require(not self.c.wire.records, "the start asked the model")

    def native(self, count):
        """The newest launch is a live child of the seat's own pane on the team's private server."""
        c = self.c
        launches = self.launches()
        require(len(launches) == count, f"{len(launches)} seat launches through the wrapper, not {count}")
        pid, argv = launches[-1]
        require("--print" in argv or "-p" in argv, "not a print-mode Claude")
        endpoint, = [p for p in (c.root / "t").glob("tmux-*/ta-*") if p.is_socket()]
        rows = c.tmux("list-panes", "-a", "-F", "#{pane_pid} #{window_name}", endpoint=endpoint).splitlines()
        pane, = [int(row.split()[0]) for row in rows if row.endswith(" echo")]
        parents = {int(p): int(q) for p, q in (r.split() for r in c.call("ps", "-axo", "pid=,ppid=").splitlines())}
        chain = [pid]
        while parents.get(chain[-1], 0) > 1:
            chain.append(parents[chain[-1]])
        require(pane in chain, "Claude does not belong to the seat's pane")
        tree = [pane]
        for owner in tree:
            tree.extend(p for p, q in parents.items() if q == owner)
        c.report["seat_processes"] = len(tree)
        return pid, argv, tree

    def send(self, i, *options):
        return self.cli("send", "--detail", *options, "echo", self.task(i), ok=False)

    def accepted(self, row, i):
        keep = ("route", "submission", "disposition", "live", "accepted", "stored", "status", "delivery_error")
        self.c.report[f"send{i}"] = {k: row.get(k) for k in keep}
        require(row["route"] == ID and row["submission"] == "accepted" and row["disposition"] == "started"
                and row["live"] is True and row["accepted"] is True and row["stored"] is True
                and not row.get("duplicate"), f"message {i} was not accepted: {self.c.report[f'send{i}']}")

    def kept(self, row, i, error=None):
        self.c.report[f"send{i}"] = {k: row.get(k) for k in ("stored", "live", "submission", "delivery_error")}
        require(row["stored"] is True and row["live"] is False and row["submission"] == "not_attempted"
                and (error is None or row["delivery_error"].startswith(error)),
                f"message {i} was not just stored: {self.c.report[f'send{i}']}")

    def finished(self, *turns):
        """Exactly these turns ran, in order, and the seat had time to read the last result."""
        c = self.c
        c.wait(lambda: self.ended == list(turns), f"turns {self.ended} ended, not {list(turns)}", 40)
        time.sleep(1.5)
        c.wire.check()
        c.report["model_turns"] = list(self.turns)
        require(self.turns == list(turns) and self.ended == list(turns), f"model turns {self.turns}, not {list(turns)}")
        require(len(self.sessions) == 1, "more than one Claude session")
        mail = self.cli("inbox", "leader", "-n", "50")["messages"]
        rows = sorted((m["sender"], m["content"]) for m in mail)
        require(rows == [("echo", f"ANSWER{i}{c.token}") for i in sorted(turns)], "not exactly one reply for each turn")

    def inbox(self, *messages):
        rows = [m["content"] for m in self.cli("inbox", "echo", "-n", "50")["messages"]]
        require(sorted(rows) == [self.task(i) for i in sorted(messages)], "the seat's inbox lost or repeated a message")

    def stop(self):
        c = self.c
        pids = self.native(len(self.launches()))[2]
        sockets = [p for p in c.root.rglob("*") if p.is_socket()]  # tmux servers and the relay
        c.report["private_sockets"] = len(sockets)
        step, = self.cli("stop")["steps"]
        c.report["stop"] = {k: step[k] for k in ("ok", "session_closed", "residuals")}
        require(step["ok"] and step["session_closed"] and not any(step["residuals"].values()), "unverified stop")
        table = {int(p) for p in c.call("ps", "-axo", "pid=").split()}
        require(not table & set(pids), "a seat process outlived the stop")
        c.tmux("kill-session", "-t", "leader", check=False)

        def closed(endpoint):
            with socket.socket(socket.AF_UNIX) as client:
                return client.connect_ex(str(endpoint)) in (errno.ECONNREFUSED, errno.ENOENT)

        c.wait(lambda: all(closed(s) for s in sockets), "a private socket survived", 8)
        require(all(path.read_bytes() == data for path, data in self.settings.items()), "the user's settings changed")
        c.report["settings_unchanged"] = True


def run(c):
    require(c.scenario in CASES, "unknown claude_stream case")
    seat = Seat(c)
    if c.scenario == "busy":
        seat.hold = {1: threading.Event(), 2: threading.Event()}
    if c.scenario in ("permission", "bypass"):
        seat.writes[1] = c.work / "written.txt"
    seat.start(bypass=c.scenario == "bypass")

    if c.scenario == "busy":
        seat.accepted(seat.send(1), 1)
        c.wait(lambda: seat.turns == [1], "the first turn did not reach the model")
        for i in (2, 3):
            seat.kept(seat.send(i), i, ID + ": busy")
        time.sleep(1)
        require(seat.turns == [1], "a waiting message reached the model during the turn")
        seat.hold[1].set()
        c.wait(lambda: seat.turns == [1, 2], "the second message did not follow")
        time.sleep(1)
        require(seat.turns == [1, 2] and seat.ended == [1], "two messages in flight")
        require(seat.task(3) not in json.dumps(seat.requests[2]["body"]["messages"]), "two messages in one turn")
        seat.hold[2].set()
        seat.finished(1, 2, 3)
        seat.inbox(1, 2, 3)
    elif c.scenario in ("permission", "bypass"):
        argv = seat.native(1)[1]
        granted = c.scenario == "bypass"
        require(("--dangerously-skip-permissions" in argv) == granted, "wrong permission mode")
        seat.accepted(seat.send(1), 1)
        seat.finished(1)
        block, path = seat.tool_results["write", "1"], seat.writes[1]
        c.report["write"] = dict(error=bool(block.get("is_error")), exists=path.exists())
        require(path.exists() == granted and bool(block.get("is_error")) == (not granted), "wrong permission outcome")
        require(not granted or path.read_text() == "WRITTEN", "wrong file content")
        seat.accepted(seat.send(2), 2)
        seat.finished(1, 2)
    elif c.scenario == "restart":
        seat.accepted(seat.send(1), 1)
        seat.finished(1)
        old, before, _ = seat.native(1)
        seat.cli("stop", "echo")
        seat.kept(seat.send(2), 2)
        seat.cli("start", "echo", "--session", "preserve")
        new, after, _ = seat.native(2)
        session, = seat.sessions
        require(new != old and before[before.index("--session-id") + 1] == session
                and after[after.index("--resume") + 1] == session and "--session-id" not in after,
                "the restart did not resume the same session in a new process")
        time.sleep(3)
        require(seat.turns == [1], "a stored message or the history was submitted by the restart")
        seat.accepted(seat.send(3), 3)
        seat.finished(1, 3)
        history = json.dumps(seat.requests[3]["body"]["messages"])
        require(history.count(seat.task(1)) == 1 and seat.task(2) not in history, "the resumed history is wrong")
        c.report["resumed"] = True
        seat.inbox(1, 2, 3)
    else:
        same = ("--message-id", "m52-" + c.token)
        first = seat.send(1, *same)
        seat.accepted(first, 1)
        seat.finished(1)
        require("Team Agent" in json.dumps(seat.requests[1]["body"]["messages"][-1]), "no team envelope")
        count = len(c.wire.records)
        again = seat.send(1, *same)
        c.report["retry"] = {k: again.get(k) for k in ("duplicate", "submission", "stored")}
        require(again["duplicate"] is True and again["message_id"] == first["message_id"], "the retry is a new message")
        time.sleep(2)
        require(len(c.wire.records) == count, "the retry asked the model again")
        seat.finished(1)
        seat.inbox(1)
    seat.stop()


if __name__ == "__main__":
    operate()
