"""Offline legacy Cursor worker over the Agent Client Protocol (`provider: cursor_acp`).

Two kinds of evidence, never merged:
- `real-*` runs the installed programs without a login: the legacy one must get as far as the
  protocol allows and be refused for want of a login; the merged Grok build must be refused by name.
- `peer-*` runs the scripted peer from tests/fixtures/m52 behind a user wrapper. It proves what
  Team Agent does. It says nothing about replies, resume, permissions or tools of the real Cursor.
A live Cursor turn needs a login, so every report carries `live_turn: unverified`.

Pass both private installs: `--prefix <cursor> --prefix <grok>`.
"""
import errno
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import socket
import subprocess
import sys
import time

from core import require

NATIVE = "cursor-agent"
DIRS = ("peer",)
ID = "cursor_acp"
MODEL = "fixture-model"
LEGACY = re.compile(r"\d{4}\.\d{2}\.\d{2}-[0-9a-f]+")
WORDS = {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ok"}}
OPTIONS = [dict(optionId="yes", name="Allow", kind="allow_once"), dict(optionId="no", name="Reject", kind="reject_once"),
           dict(optionId="never", name="Never", kind="reject_always")]


def serve():
    """Runs in the operator's pane, which leads the team: one CLI command per request file."""
    while True:
        for path in sorted(Path("../agenda").glob("*.ask")):
            args = json.loads(path.read_text())
            path.unlink()
            proc = subprocess.run(["team-agent", *args, "--team", "current", "--json"], stdin=subprocess.DEVNULL,
                                  capture_output=True, text=True)
            done = path.with_suffix(".tmp")
            done.write_text(json.dumps(dict(code=proc.returncode, out=proc.stdout, err=proc.stderr)))
            done.rename(path.with_suffix(".json"))
        time.sleep(0.02)


class Team:
    def __init__(self, c):
        self.c, self.count = c, 0
        self.launches = c.root / "launches"
        self.log = c.root / "peer/acp.log"
        c.tmux("new-session", "-d", "-x", "154", "-y", "42", "-s", "leader", sys.executable, "-BsES", __file__)

    def ask(self, *args):
        self.count += 1
        path = self.c.root / f"agenda/{self.count:03}.ask"
        temp = path.with_suffix(".new")
        temp.write_text(json.dumps(args))
        temp.rename(path)
        return path.with_suffix(".json")

    def answer(self, path, timeout=60):
        self.c.wait(path.exists, "no answer from the CLI", timeout)
        raw = json.loads(path.read_text())
        text = raw["out"] + raw["err"]
        try:
            data = json.loads(raw["out"])
        except ValueError:
            data = {}
        return raw["code"], data, text

    def cli(self, *args, timeout=60):
        return self.answer(self.ask(*args), timeout)

    def start(self, timeout=60):
        return self.cli("start", "echo", "--provider", ID, "--model", MODEL, "--bypass", "false",
                        "--role", "ROLE" + self.c.token, timeout=timeout)

    def send(self, text):
        return self.cli("send", "--detail", "echo", text)[1]

    def wrap(self, target):
        """The user's own wrapper, first on PATH: note pid and arguments, then become the program."""
        path = self.c.root / "bin/cursor-agent"
        path.write_text(f'#!/bin/sh\nprintf \'%s %s\\n\' "$$" "$*" >> {shlex.quote(str(self.launches))}\n'
                        f'exec {shlex.quote(str(target))} "$@"\n')
        path.chmod(0o555)

    def launched(self):
        rows = self.launches.read_text().splitlines() if self.launches.exists() else []
        return [(int(pid), args.split()) for pid, _, args in (row.partition(" ") for row in rows)]

    def alive(self, pid):
        stat = self.c.call("ps", "-p", str(pid), "-o", "stat=", check=False)
        return bool(stat) and not stat.startswith("Z")

    def row(self):
        path = self.c.work / ".team/runtime/state.json"
        state = json.loads(path.read_text()) if path.exists() else {}
        return state.get("teams", {}).get("current", {}).get("agents", {}).get("echo", {})

    def seat_panes(self):
        found = []
        for endpoint in (self.c.root / "t").glob("tmux-*/*"):
            panes = self.c.tmux("list-panes", "-a", "-F", "#{window_name} #{pane_dead}", endpoint=endpoint, check=False)
            found += [line for line in panes.splitlines() if line == "echo 0"]
        return found

    def clean(self):
        """After a refused start or a stop: no program, pane or relay socket of the seat."""
        self.c.wait(lambda: not any(self.alive(pid) for pid, _ in self.launched()), "the program is still running", 10)
        require(not self.seat_panes(), "a pane of the seat remains")
        require(not [p for p in (self.c.root / "t").rglob("rpc") if p.is_socket()], "a relay socket remains")
        for home in (self.c.root / "h", self.c.work):
            require(not (home / ".cursor/mcp.json").exists(), "Cursor configuration was written")
        require(not (self.c.work / ".cursor").exists(), "project Cursor folder was written")

    # -- scripted peer ---------------------------------------------------------------------
    def script(self, turns, **more):
        temp = self.c.root / "peer/acp.tmp"
        temp.write_text(json.dumps(dict(version="2026.12.23-045d656", model=MODEL, turns=turns, **more)))
        temp.rename(self.c.root / "peer/acp.json")

    def install(self, turns, **more):
        body = (self.c.root / "code/fake_acp.py").read_text()
        peer = self.c.root / "peer/cursor-agent"
        peer.write_text(f"#!{sys.executable} -BsES\n{body}")
        peer.chmod(0o555)
        self.script(turns, **more)
        self.wrap(peer)

    def entries(self):
        return [json.loads(line) for line in self.log.read_text().splitlines()] if self.log.exists() else []

    def frames(self, method):
        return [e["in"]["params"] for e in self.entries() if e.get("in", {}).get("method") == method]

    def prompts(self):
        return ["".join(part["text"] for part in p["prompt"]) for p in self.frames("session/prompt")]

    def boot(self):
        code, data, text = self.start()
        require(code == 0 and data.get("ok"), "start failed: " + text[-600:])
        row = self.row()
        require(row.get("provider") == ID and row.get("status") == "running", "the seat is not a running cursor_acp seat")
        runs = [args for _, args in self.launched() if args != ["--version"]]
        require(runs == [["--model", MODEL, "acp"]], f"unexpected launches: {runs}")
        require(len(self.seat_panes()) == 1, "the seat has no pane of its own")
        return row

    def halt(self):
        code, data, text = self.cli("stop")
        require(code == 0 and data.get("ok"), "stop failed: " + text[-600:])
        step, = data["steps"]
        self.c.report["stop"] = {k: step.get(k) for k in ("ok", "session_closed", "residuals")}
        require(step["session_closed"] and not any(step["residuals"].values()), "stop left something behind")
        self.clean()


def accepted(receipt):
    require(receipt.get("stored") is True and receipt.get("live") is True and receipt.get("submission") == "accepted"
            and receipt.get("route") == ID, "not accepted on its own route: " + json.dumps(receipt)[-500:])


def waiting(receipt):
    require(receipt.get("stored") is True and receipt.get("live") is False
            and receipt.get("submission") == "not_attempted"
            and str(receipt.get("delivery_error")).startswith(ID + ": busy"),
            "busy mail must wait in the inbox: " + json.dumps(receipt)[-500:])


def programs(c):
    """Every real cursor-agent on PATH, told apart by its own version text, never by its place."""
    found = {}
    for folder in c.env["PATH"].split(":"):
        path = Path(folder) / "cursor-agent"
        if path.exists() and path.parent != c.root / "bin":
            text = c.call(str(path), "--version")
            found.setdefault("legacy" if LEGACY.fullmatch(text) else "unified" if "[unified]" in text else "other",
                             (path, text))
    return found


def handshake(c, program):
    """What the real program answers without a login, asked directly and not through Team Agent."""
    p = subprocess.Popen([str(program), "acp"], cwd=c.work, env=c.env, text=True, stdin=subprocess.PIPE,
                         stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)

    def ask(key, method, params):
        p.stdin.write(json.dumps(dict(jsonrpc="2.0", id=key, method=method, params=params)) + "\n")
        p.stdin.flush()
        for line in p.stdout:
            frame = json.loads(line)
            if frame.get("id") == key and "method" not in frame:
                return frame
        raise RuntimeError("the real program closed the channel")

    try:
        first = ask(1, "initialize", dict(protocolVersion=1, clientInfo=dict(name="offline", version="1"),
                                          clientCapabilities=dict(fs=dict(readTextFile=False, writeTextFile=False), terminal=False)))
        second = ask(2, "session/new", dict(cwd=str(c.work), mcpServers=[]))
    finally:
        p.kill()
        p.wait()
    return dict(protocol=first["result"]["protocolVersion"], load=first["result"]["agentCapabilities"].get("loadSession"),
                refusal=second.get("error", {}).get("message"))


def real_login(c, team):
    path, version = programs(c)["legacy"]
    c.report.update(evidence="real", program=version, handshake=handshake(c, path))
    require(c.report["handshake"]["protocol"] == 1 and "uthenticat" in str(c.report["handshake"]["refusal"]),
            "fixture: the real program was expected to ask for a login")
    team.wrap(path)
    code, data, text = team.start()
    c.report["start"] = dict(code=code, text=text[-600:])
    require(code != 0 and not data.get("ok"), "start reported success without a login")
    require(re.search(r"authenticat|log ?in", text, re.I), "the refusal does not mention the login: " + text[-400:])
    launches = [args for _, args in team.launched()]
    require(["--model", MODEL, "acp"] in launches, "the protocol channel was never opened")
    require(all(args in (["--version"], ["--model", MODEL, "acp"]) for args in launches),
            f"another mode was tried: {launches}")
    require(team.row().get("status") != "running", "the refused seat is recorded as running")
    team.clean()


def real_unified(c, team):
    path, version = programs(c)["unified"]
    c.report.update(evidence="real", program=version)
    team.wrap(path)
    code, data, text = team.start()
    c.report["start"] = dict(code=code, text=text[-600:])
    require(code != 0 and not data.get("ok"), "the merged build was accepted")
    require(ID in text and "grok_acp" in text, "the refusal must name both ids: " + text[-400:])
    launches = [args for _, args in team.launched()]
    require(launches and all(args == ["--version"] for args in launches), f"more than a version check ran: {launches}")
    require(not team.row(), "a refused seat was recorded")
    require(not list((c.root / "t").glob("tmux-*/ta-*")), "a team terminal was created before the refusal")
    team.clean()


def peer_cycle(c, team):
    reply = "ANSWER" + c.token
    team.install([[{"update": WORDS}, {"tool": {"name": "send_message", "arguments": {"to": "leader", "content": reply}}},
                   {"stop": "end_turn"}], [{"update": WORDS}, {"stop": "end_turn"}]])
    team.boot()
    accepted(team.send("TASK1" + c.token))
    c.wait(lambda: any("tool" in e for e in team.entries()), "the team tool was not answered")
    c.wait(lambda: team.cli("inbox", "leader", "-n", "20")[2].count(reply) == 1, "no single reply in the leader's inbox", 20)
    accepted(team.send("TASK2" + c.token))
    prompts = team.prompts()
    require(len(prompts) == 2 and all(f"TASK{i + 1}{c.token}" in p for i, p in enumerate(prompts)), "one turn per message")
    require([p.count("ROLE" + c.token) for p in prompts] == [1, 0], "the role belongs once, in the first prompt")
    require(not any("overlap" in e for e in team.entries()), "prompts overlapped")
    team.halt()


def peer_busy(c, team):
    team.install([[{"update": WORDS}, {"wait": "go"}, {"stop": "end_turn"}], [{"update": WORDS}, {"stop": "end_turn"}]])
    team.boot()
    accepted(team.send("TASK1" + c.token))
    waiting(team.send("TASK2" + c.token))
    waiting(team.send("TASK3" + c.token))
    time.sleep(1)
    require(len(team.prompts()) == 1 and not team.frames("session/cancel"), "the running turn was disturbed")
    (c.root / "peer/go").touch()
    c.wait(lambda: len(team.prompts()) == 3, "waiting mail was not submitted after the turn", 20)
    time.sleep(1)
    prompts = team.prompts()
    require(len(prompts) == 3 and all(f"TASK{i + 1}{c.token}" in p for i, p in enumerate(prompts)), "order or count changed")
    require(not any("overlap" in e for e in team.entries()), "prompts overlapped")
    team.halt()


def peer_bounds(c, team):
    team.install([[{"permission": OPTIONS}, {"stop": "end_turn"}], [{"silent": True}]])
    team.boot()
    accepted(team.send("TASK1" + c.token))

    def verdict():
        entries = team.entries()
        asked = next((e for e in entries if e.get("in", {}).get("method") == "session/prompt"), None)
        told = next((e for e in entries if "outcome" in (e.get("in", {}).get("result") or {})), None)
        return (told["in"]["result"]["outcome"], round((told["t"] - asked["t"]) * 1000)) if told else None

    outcome, elapsed = c.wait(verdict, "the permission question was left open", 15)
    c.report["permission"] = dict(outcome=outcome, ms=elapsed)
    require(outcome.get("optionId") == "no" and elapsed < 10_000, f"wrong or late refusal: {outcome} after {elapsed} ms")
    sent = team.send("TASK2" + c.token)
    c.report["silent"] = {k: sent.get(k) for k in ("stored", "live", "submission", "delivery_error")}
    require(sent.get("stored") is True and sent.get("live") is not True and sent.get("submission") == "uncertain",
            "no evidence must be reported as uncertain: " + json.dumps(sent)[-500:])
    time.sleep(6)
    require(len(team.prompts()) == 2, "an uncertain message was submitted again")
    team.halt()


def peer_restart(c, team):
    team.install([[{"update": WORDS}, {"stop": "end_turn"}]], ignore_eof=True)
    before = team.boot()
    accepted(team.send("TASK1" + c.token))
    code, data, text = team.cli("restart", "--session", "preserve", timeout=100)
    require(code == 0 and data.get("ok"), "restart failed: " + text[-600:])
    after = team.row()
    loads = team.frames("session/load")
    require(after["session_id"] == before["session_id"] and [p["sessionId"] for p in loads] == [before["session_id"]],
            "the conversation was not resumed under its own id")
    first, second = [pid for pid, args in team.launched() if args[-1] == "acp"]
    require(not team.alive(first) and team.alive(second), "the program was not replaced")
    require(len(team.prompts()) == 1, "history or old mail was submitted again")
    accepted(team.send("TASK2" + c.token))
    prompts = team.prompts()
    require(len(prompts) == 2 and "ROLE" + c.token not in prompts[1] and "TASK2" + c.token in prompts[1],
            "a resumed conversation gets the new message only")
    # The peer ignores its closed input, as the legacy program does: only a signal ends it.
    team.halt()
    require(not any("exit" in e for e in team.entries()), "fixture: the peer left on its own")


CASES = {"real-login": real_login, "real-unified": real_unified, "peer-cycle": peer_cycle,
         "peer-busy": peer_busy, "peer-bounds": peer_bounds, "peer-restart": peer_restart}


def run(c):
    c.report.update(evidence="scripted peer", live_turn="unverified: needs a Cursor login")
    team = Team(c)
    CASES[c.scenario](c, team)
    c.tmux("kill-session", "-t", "leader", check=False)

    def closed(endpoint):
        with socket.socket(socket.AF_UNIX) as client:
            return client.connect_ex(str(endpoint)) in (errno.ECONNREFUSED, errno.ENOENT)

    c.wait(lambda: all(closed(s) for s in [c.socket, *(c.root / "t").glob("tmux-*/*")]), "tmux sockets survived", 8)
    require(not c.wire.records, "a model request was made")


if __name__ == "__main__":
    serve()
