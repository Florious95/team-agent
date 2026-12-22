"""Offline Claude Code cold sends against a worker whose composer is not there yet (M42).

An operator pane starts a real Claude worker and sends with no readiness probe. A
`claude` wrapper on PATH, the public seam a user's own wrapper has, holds the boot
back or raises one of Claude's own startup confirmations. The oracle is Claude: a
send that reports physical delivery must become exactly one native user turn.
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
import time

from core import checked_base, require
from wire import Reply


MODEL = "claude-sonnet-4-6"
# `start` polls the new pane for about 15 s. One boot fits that budget; the other outlasts it but
# still fits the 60 s input deadline of `send`.
BOOT_S = {"slow-boot": 6, "late-boot": 22}
FAKE_KEY = "m42-fixture-only-not-a-real-credential"
DIALOG = "Do you want to use this API key?"
CASES = ("ready", "cold-0", "code-mode", "slow-boot", "late-boot", "dialog-0", "dialog-settled", "dialog-rescue",
         "dialog-join", "dialog-restart", "brief-consumed")


def brief(token):
    """A normal multi-line assignment. Claude folds this paste and records it inside <pasted_content>."""
    return "\n".join(["TASK1" + token, "", *(f"- step {i} of an assignment long enough to be folded" for i in range(30))])


def drive(token, settle, kind):
    """Runs in the operator's pane. Keep start, timing and send in one process."""
    def cli(name, *args):
        proc = subprocess.run(["team-agent", *args, "--team", "current", "--json"], capture_output=True, text=True)
        done = time.monotonic_ns()
        Path(name + ".json").write_text(json.dumps(dict(code=proc.returncode, out=proc.stdout, err=proc.stderr[-800:])))
        return done

    def start(name, seat):
        return cli(name, "start", seat, "--provider", "claude", "--model", MODEL, "--bypass", "true", "--role", "ROLE" + token)

    # The team already runs, with a healthy Claude, before the launch that meets the dialog.
    if kind == "join":
        cli("before", "start", "first", "--provider", "claude", "--model", MODEL, "--bypass", "true", "--role", "ROLE" + token)
    elif kind == "restart":
        start("before", "echo")
        cli("halt", "stop", "echo")
    Path("dialog.on").touch()
    started = cli("start", "start", "echo") if kind == "restart" else start("start", "echo")
    if settle == "ready":
        end = time.monotonic() + 20
        while not Path("ready").exists() and time.monotonic() < end:
            time.sleep(0.01)
    else:
        time.sleep(float(settle))
    sending = time.monotonic_ns()
    sent = cli("send1", "send", "--detail", "echo", brief(token) if kind == "brief" else "TASK1" + token)
    Path("timing.tmp").write_text(json.dumps(dict(gap_ms=(sending - started) / 1e6, send_ms=(sent - sending) / 1e6)))
    Path("timing.tmp").rename("timing")
    # Only the bound leader pane may stop the team.
    while not Path("stop.request").exists():
        time.sleep(0.05)
    cli("stop.tmp", "stop")
    Path("stop.tmp.json").rename("stop.json")


def run(c):
    require(c.scenario in CASES, "unknown startup case")
    dialog = c.scenario.startswith("dialog")
    config = c.root / "h/.claude"
    config.mkdir()
    # Worker launches drop CLAUDE_CODE_TMPDIR from the environment; settings keep it in the sandbox.
    extra = dict(CLAUDE_CODE_TMPDIR=c.env["TMPDIR"], CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1",
                 ENABLE_TOOL_SEARCH="false")
    c.env.update(extra, CLAUDE_CONFIG_DIR=str(config), ANTHROPIC_BASE_URL=checked_base(c.base, c.port),
                 ANTHROPIC_AUTH_TOKEN="m35-fixture-only", DISABLE_AUTOUPDATER="1", DISABLE_TELEMETRY="1", DISABLE_ERROR_REPORTING="1")
    (config / ".claude.json").write_text(json.dumps(dict(
        hasCompletedOnboarding=True, projects={str(c.work): {"hasTrustDialogAccepted": True}})))
    (config / "settings.json").write_text(json.dumps(dict(env=extra, skipDangerousModePermissionPrompt=True)))
    real = shutil.which("claude", path=c.env["PATH"])
    prelude = (f"sleep {BOOT_S[c.scenario]}" if c.scenario in BOOT_S
               else "export CLAUDE_CODE_EXPERIMENTAL_CODE_MODE=1" if c.scenario == "code-mode"
               else f"[ ! -e {shlex.quote(str(c.work / 'dialog.on'))} ] || export ANTHROPIC_API_KEY={FAKE_KEY}" if dialog else ":")
    wrapper = c.root / "bin/claude"
    # Only the worker launch is affected; version probes stay fast.
    wrapper.write_text(f'#!/bin/sh\ncase " $* " in *" --append-system-prompt "*) {prelude};; esac\n'
                       f'export CLAUDE_CODE_TMPDIR={shlex.quote(c.env["TMPDIR"])}\n'
                       f'exec {shlex.quote(real)} "$@"\n')
    wrapper.chmod(0o555)

    task, second = "TASK1" + c.token, "TASK2" + c.token
    turns = c.report["model_turns"] = []

    def script(request):
        content = json.dumps(request["body"]["messages"][-1]["content"])
        turns.extend(name for name, text in (("task1", task), ("task2", second)) if text in content)
        return Reply(text="REPLIED")

    c.wire.script = script

    def worker():
        endpoints = list((c.root / "t").glob("tmux-*/ta-*"))
        if not endpoints:
            return None
        panes = c.tmux("list-panes", "-a", "-F", "#{pane_id} #{window_name}", endpoint=endpoints[0], check=False)
        return next(((endpoints[0], line.split()[0]) for line in panes.splitlines() if line.endswith(" echo")), None)

    def frame():
        found = worker()
        return c.tmux("capture-pane", "-p", "-t", found[1], endpoint=found[0], check=False) if found else ""

    def composer(text):
        # Claude draws its input row between two full-width rules; a dialog has only the top one.
        rows = [line.rstrip() for line in text.splitlines()]
        # The worker's name is drawn inside the top rule.
        rules = [i for i, row in enumerate(rows) if len(row) >= 40 and row[0] == row[-1] == "─"]
        return len(rules) >= 2 and rows[rules[-2] + 1].startswith("❯")

    settle = {"ready": "ready", "dialog-settled": "5"}.get(c.scenario, "0")
    began = time.monotonic()
    c.tmux("new-session", "-d", "-x", "154", "-y", "42", "-s", "leader",
           sys.executable, "-BsES", __file__, c.token, settle,
           {"brief-consumed": "brief", "dialog-join": "join", "dialog-restart": "restart"}.get(c.scenario, "line"))
    marks = c.report["startup_ms"] = {}
    done = c.work / "timing"

    def observe():
        text, now = frame(), round((time.monotonic() - began) * 1000)
        if DIALOG in text:
            marks.setdefault("dialog", now)
        if composer(text):
            marks.setdefault("composer", now)
            (c.work / "ready").touch()
        if (c.work / "start.json").exists():
            marks.setdefault("start_returned", now)
        if done.exists():
            marks.setdefault("send_returned", now)
        return "send_returned" in marks

    c.wait(observe, "start and send did not return", 100)  # A fixed send may use its whole 60 s deadline.
    c.report["timing"] = json.loads(done.read_text())
    for name in ("start", "send1"):
        raw = json.loads((c.work / (name + ".json")).read_text())
        c.report[name] = dict(code=raw["code"], **(json.loads(raw["out"]) if raw["out"].strip() else {"err": raw["err"]}))
    start = c.report["start"]
    if (c.work / "before.json").exists():
        require(json.loads((c.work / "before.json").read_text())["code"] == 0, "the healthy launch failed")
        # The dialog belongs to a launch into existing state, where success was once reported unconditionally.
        require(not start["ok"], "start reported success while a dialog blocked the worker")
    if (dialog or c.scenario == "late-boot") and not start["ok"]:
        # No composer appeared: only an honest partial launch that keeps the worker's pane may replace success.
        require(start.get("status") == "partial" and "non_composer:" in start["steps"][0]["error"] and worker(),
                "blocked start was neither a success nor a kept partial launch")
    else:
        require(start["code"] == 0 and start["ok"], "start failed")
    sent = c.report["send1"]
    c.report["frame_after_send"] = [row for row in frame().splitlines() if row.strip()][-14:]

    def rescue():
        sides = [json.loads(p.read_text()) for p in (c.work / ".team/inbox").glob("*/echo/.submission/*.json")]
        return sides[0] if sides else {}

    def settle_rescue():
        # The delayed check is the last safety net: due 90 s after the submit, closed by 120 s.
        c.wait(lambda: rescue().get("rescue") != "scheduled", "rescue verdict", 125)
        c.report["rescue"] = rescue()
        c.report["rescue_after_ms"] = round((time.monotonic() - began) * 1000) - marks["send_returned"]
        c.report["frame_after_rescue"] = [row for row in frame().splitlines() if row.strip()][-14:]

    def usable_after_refusal():
        require(sent.get("stored") is True, "undelivered message was not kept in the inbox")
        require(sent.get("submission") == "not_attempted" or sent["status"] == "stored" and "delivery_error" not in sent,
                "a refused send left an attempted submission")
        require(not list((c.work / ".team/submit-followups").glob("*/jobs/*.json")), "a refused send scheduled a rescue")
        c.wait(lambda: composer(frame()), "composer", 30)
        again = json.loads(c.call("team-agent", "send", "--detail", "echo", second, "--team", "current", "--json"))
        require(again["delivery"] == "physical", "later send was not live")
        c.wait(lambda: "task2" in turns, "later message", 15)
        require(turns == ["task2"], "a refused message was replayed")
        kept = json.loads(c.call("team-agent", "inbox", "echo", "-n", "5", "--team", "current", "--json"))
        require([task in m["content"] for m in kept["messages"]].count(True) == 1, "refused message left the inbox")

    claimed = sent.get("delivery") == "physical" or sent.get("live") is True
    failure = None
    try:
        if dialog:
            c.report["dialog_intact"] = DIALOG in frame()
            require("dialog" in marks, "fixture dialog never appeared")
            # A key pressed here is a decision made, and saved, in the user's name.
            answers = json.loads((config / ".claude.json").read_text()).get("customApiKeyResponses", {})
            c.report["dialog_answer_saved"] = [k for k, v in answers.items() if v]
            if c.scenario == "dialog-rescue" and claimed:
                settle_rescue()
            problems = []
            if claimed:
                problems.append("send claimed physical delivery into a startup dialog")
            if not c.report["dialog_intact"]:
                problems.append("send answered the startup dialog for the user")
            if c.report.get("rescue", {}).get("rescue", "").startswith("not_needed") and not turns:
                problems.append("rescue closed a lost message as not_needed")
            require(not problems, "; ".join(problems))
            endpoint, pane = worker()
            c.tmux("send-keys", "-t", pane, "Enter", endpoint=endpoint)  # The user answers.
            usable_after_refusal()
        elif c.scenario == "late-boot" and not claimed:
            usable_after_refusal()  # Failing closed on a starting screen is as valid as waiting for it.
        else:
            require(claimed, "cold send was not delivered")
            c.wait(lambda: observe() and "composer" in marks, "composer", 30)
            try:
                c.wait(lambda: "task1" in turns, "native turn", 12)
            except TimeoutError:
                c.report["frame_lost"] = [row for row in frame().splitlines() if row.strip()][-14:]
                settle_rescue()
                time.sleep(3)
                c.report["recovered_by_rescue"] = "task1" in turns
                raise RuntimeError("send claimed physical delivery but Claude did not receive the message"
                                   + (" until the rescue" if turns else "; rescue did not recover it"))
            time.sleep(1)
            require(turns == ["task1"], "message was not delivered exactly once")
            if c.scenario == "brief-consumed":
                settle_rescue()
                require(c.report["rescue"].get("rescue") == "not_needed(consumed)",
                        "a delivered brief is recorded exactly like a lost one")
    except (RuntimeError, TimeoutError) as error:
        failure = error  # Stop the team even when RED, so cleanup is proven either way.
    (c.work / "stop.request").touch()
    c.wait((c.work / "stop.json").exists, "team stop", 20)
    raw = json.loads((c.work / "stop.json").read_text())
    c.report["stop_raw"] = None if raw["code"] == 0 else (raw["out"] + raw["err"])[-900:]
    stop = json.loads(raw["out"])["steps"][0]
    c.report["stop"] = {k: stop[k] for k in ("ok", "session_closed", "residuals")}
    c.tmux("kill-session", "-t", "leader", check=False)

    def closed(endpoint):
        with socket.socket(socket.AF_UNIX) as client:
            return client.connect_ex(str(endpoint)) in (errno.ECONNREFUSED, errno.ENOENT)

    c.wait(lambda: all(closed(s) for s in [c.socket, *(c.root / "t").glob("tmux-*/*")]), "tmux sockets survived", 8)
    if failure:
        raise failure
    require(stop["ok"] and stop["session_closed"] and not any(stop["residuals"].values()), "unverified stop")


if __name__ == "__main__":
    drive(*sys.argv[1:])
