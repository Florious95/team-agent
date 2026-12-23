"""Offline Claude Code restarts that keep a long session (TA-3, #679).

A real Claude worker answers at length, so a resumed session fills the screen without the startup
banner. A named start and a whole-team restart must both report success. A message stored while the
seat was down stays in the inbox, and each later message becomes exactly one native turn.
"""
import errno
import json
from pathlib import Path
import shlex
import shutil
import socket
import subprocess
import sys
import time

from core import checked_base, require
from wire import Reply


MODEL = "claude-sonnet-4-6"
BANNER = "Claude Code"


def drive(token):
    """Runs in the operator's pane, which leads the team."""
    def cli(name, *args):
        proc = subprocess.run(["team-agent", *args, "--team", "current", "--json"], capture_output=True, text=True)
        temp = Path(name + ".tmp")
        temp.write_text(json.dumps(dict(code=proc.returncode, out=proc.stdout, err=proc.stderr[-800:])))
        temp.rename(name + ".json")

    def wait_file(name):
        end = time.monotonic() + 60
        while not Path(name).exists():
            if time.monotonic() > end:
                sys.exit(1)
            time.sleep(0.05)

    cli("start", "start", "echo", "--provider", "claude", "--model", MODEL, "--bypass", "true", "--role", "ROLE" + token)
    cli("send1", "send", "--detail", "echo", "TASK1" + token)
    wait_file("answered1")
    cli("halt", "stop", "echo")
    cli("waiting", "send", "--detail", "echo", "WAIT" + token)
    cli("named", "start", "echo", "--session", "preserve")
    wait_file("framed-named")
    cli("send2", "send", "--detail", "echo", "TASK2" + token)
    wait_file("answered2")
    cli("team", "restart", "--session", "preserve")
    wait_file("framed-team")
    cli("send3", "send", "--detail", "echo", "TASK3" + token)
    wait_file("answered3")
    cli("inbox", "inbox", "echo", "-n", "20")
    cli("stop", "stop")


def run(c):
    require(c.scenario == "long", "unknown resume case")
    config = c.root / "h/.claude"
    config.mkdir()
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

    texts = {name: name.upper() + c.token for name in ("task1", "task2", "task3", "wait")}
    turns = c.report["model_turns"] = []
    history = {}
    long_answer = "\n".join(f"- line {i} of an answer longer than the screen" for i in range(80))

    def script(request):
        messages = request["body"]["messages"]
        content = json.dumps(messages[-1]["content"])
        for name, text in texts.items():
            if text in content:
                turns.append(name)
                history[name] = json.dumps(messages[:-1])
        return Reply(text=long_answer)

    c.wire.script = script

    def frame():
        endpoints = list((c.root / "t").glob("tmux-*/ta-*"))
        if not endpoints:
            return ""
        panes = c.tmux("list-panes", "-a", "-F", "#{pane_id} #{window_name}", endpoint=endpoints[0], check=False)
        pane = next((line.split()[0] for line in panes.splitlines() if line.endswith(" echo")), None)
        # Startup reads the full capture, so look for the banner in the history too.
        return c.tmux("capture-pane", "-p", "-S", "-", "-t", pane, endpoint=endpoints[0], check=False) if pane else ""

    def receipt(name):
        raw = json.loads((c.work / (name + ".json")).read_text())
        data = json.loads(raw["out"]) if raw["out"].strip() else {"err": raw["err"]}
        keep = ("ok", "status", "stored", "live", "submission", "delivery", "delivery_error")
        c.report[name] = dict(code=raw["code"], **{k: data[k] for k in keep if k in data})
        return raw["code"], data

    c.tmux("new-session", "-d", "-x", "154", "-y", "42", "-s", "leader", sys.executable, "-BsES", __file__, c.token)
    problems = []

    def answered(i):
        name = f"task{i}"
        c.wait(lambda: name in turns, name + " did not reach Claude", 40)
        c.wait(lambda: "line 79" in frame(), name + " answer not drawn", 15)
        time.sleep(1)
        (c.work / f"answered{i}").touch()

    def restarted(name):
        c.wait((c.work / (name + ".json")).exists, name + " did not return", 60)
        code, data = receipt(name)
        rows = frame()
        c.report[name]["banner"] = BANNER in rows
        c.report[name]["frame"] = [row for row in rows.splitlines() if row.strip()][-8:]
        require(BANNER not in rows, "fixture: the resumed screen still shows the banner, so it proves nothing")
        if code != 0 or data.get("ok") is not True:
            problems.append(f"{name} restart that keeps a long session exited {code}: {json.dumps(data)[-600:]}")
        (c.work / ("framed-" + name)).touch()

    answered(1)
    restarted("named")
    answered(2)
    restarted("team")
    answered(3)
    c.wait((c.work / "stop.json").exists, "team stop", 30)
    require(receipt("start")[0] == 0 and receipt("halt")[0] == 0, "fixture: first start or stop failed")
    waiting = receipt("waiting")[1]
    require(waiting.get("stored") is True and waiting.get("live") is not True, "fixture: the message was not left waiting")
    for i in (1, 2, 3):
        require(receipt(f"send{i}")[1].get("delivery") == "physical", f"send{i} was not live")
    if turns != ["task1", "task2", "task3"]:
        problems.append(f"expected one turn for each sent message and none for the waiting one, got {turns}")
    for name in ("task2", "task3"):
        if texts["task1"] not in history[name]:
            problems.append(name + " lost the old session")
    kept = [m["content"] for m in receipt("inbox")[1]["messages"]]
    if [kept.count(texts[name]) for name in ("wait", "task2", "task3")] != [1, 1, 1]:
        problems.append("a message is missing from the inbox or stored twice")
    code, data = receipt("stop")
    stop = data["steps"][0]
    c.report["stop"] = {k: stop[k] for k in ("ok", "session_closed", "residuals")}
    c.tmux("kill-session", "-t", "leader", check=False)

    def closed(endpoint):
        with socket.socket(socket.AF_UNIX) as client:
            return client.connect_ex(str(endpoint)) in (errno.ECONNREFUSED, errno.ENOENT)

    c.wait(lambda: all(closed(s) for s in [c.socket, *(c.root / "t").glob("tmux-*/*")]), "tmux sockets survived", 8)
    require(not problems, "; ".join(problems))
    require(code == 0 and stop["ok"] and stop["session_closed"] and not any(stop["residuals"].values()), "unverified stop")


if __name__ == "__main__":
    drive(*sys.argv[1:])
