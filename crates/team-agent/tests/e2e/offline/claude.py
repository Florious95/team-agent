"""Offline Claude Code: real leader Bash → start/send → real worker MCP → leader."""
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


MODEL = "claude-sonnet-4-6"
MCP = "mcp__team_orchestrator__"
SEND = MCP + "send_message"


def check_env(env, root, base):
    require(not any(k.lower().endswith(("proxy", "api_key")) for k in env), "proxy or key leaked")
    require(env["HOME"] == str(root / "h") and env["CLAUDE_CONFIG_DIR"] == str(root / "h/.claude")
            and env["ANTHROPIC_BASE_URL"] == base and env["ANTHROPIC_AUTH_TOKEN"] == "m35-fixture-only"
            and shutil.which("team-agent", path=env["PATH"]) == str(root / "bin/team-agent"),
            "host configuration or candidate mismatch")


def prepare(c):
    proof = c.report["egress"]
    require(all(proof[k] == "EPERM" for k in ("bind", "other_port", "udp", "tcp"))
            and proof["dns"] == "EAI_NONAME" and proof["invalid_origins_rejected"] == 4
            and proof["loopback"] == 204, "egress not pinned")
    require(c.scenario in ("cold-0", "cold-100", "cold-500", "busy", "restart"), "unknown Claude case")
    config = c.root / "h/.claude"
    config.mkdir()
    # Use the temporary native home layout so session capture reads the real transcripts.
    extra = dict(CLAUDE_CODE_TMPDIR=c.env["TMPDIR"], CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1",
                 ENABLE_TOOL_SEARCH="false")
    c.env.update(extra, CLAUDE_CONFIG_DIR=str(config), ANTHROPIC_BASE_URL=checked_base(c.base, c.port),
                 ANTHROPIC_AUTH_TOKEN="m35-fixture-only", DISABLE_AUTOUPDATER="1",
                 DISABLE_TELEMETRY="1", DISABLE_ERROR_REPORTING="1")
    check_env(c.env, c.root, c.base)
    (config / ".claude.json").write_text(json.dumps(dict(
        hasCompletedOnboarding=True, projects={str(c.work): {"hasTrustDialogAccepted": True}})))
    allow = [f"Bash({sys.executable} -BsES {__file__}:*)", SEND]
    (config / "settings.json").write_text(json.dumps(dict(env=extra, permissions={"allow": allow})))
    c.report.update(scope="team_lifecycle", isolated_config=True, proxy=False)


def drive(step, token, scenario, base):
    """Executed by Claude's Bash, never by the wire handler. Keep the timing in one process."""
    root = Path(__file__).resolve().parents[1]
    check_env(os.environ, root, base)
    require(Path.cwd() == root / "w", "wrong workspace")

    def cli(name, *args):
        proc = subprocess.run(["team-agent", *args, "--team", "current", "--json"], capture_output=True)
        received = time.monotonic_ns()
        Path(name + ".json").write_bytes(proc.stdout)
        require(proc.returncode == 0 and json.loads(proc.stdout)["ok"], "failed " + name)
        return received

    def wait_file(name):
        end = time.monotonic() + 12
        while not Path(name).exists():
            require(time.monotonic() < end, "busy handshake timeout")
            time.sleep(0.01)

    if step == "hold":
        Path("open").touch()
        wait_file("release")
        print("RELEASED")
    elif step == "start":
        start = cli("start", "start", "echo", "--provider", "claude", "--model", MODEL,
                    "--bypass", "false", "--role", "ROLE" + token)
        delay = int(scenario.split("-")[1]) if scenario.startswith("cold-") else 0
        deadline = start + delay * 1_000_000
        while (remaining := deadline - time.monotonic_ns()) > 0:
            time.sleep(min(remaining / 1e9, 0.01))  # Bound Darwin timer coalescing; no readiness probes.
        send = time.monotonic_ns()
        try:
            cli("send1", "send", "--detail", "echo", "TASK1" + token)
        finally:
            Path("timing").write_text(json.dumps(dict(target_ms=delay, actual_ms=(send - start) / 1e6)))
        if scenario == "busy":
            # The second send must complete while the worker's actual Bash invocation is blocked.
            wait_file("open")
            cli("send2", "send", "--detail", "echo", "TASK2" + token)
            Path("release").touch()
    elif step == "restart":
        cli("restart", "restart", "--session", "preserve")
        cli("send2", "send", "--detail", "echo", "TASK2" + token)
    else:
        require(step == "stop", "unknown action")
        cli("stop", "stop")


def run(c):
    prepare(c)
    busy, restart = c.scenario == "busy", c.scenario == "restart"
    turns = (1, 2) if busy or restart else (1,)
    tasks = {i: f"TASK{i}" + c.token for i in turns}
    answers = {i: f"ANSWER{i}" + c.token for i in turns}
    boot, role = "BOOT" + c.token, "ROLE" + c.token
    replied = {i: threading.Event() for i in turns}
    seen = c.report["steps"] = []
    sessions = c.report["sessions"] = {}
    requests, reply_ids = {}, {}

    def once(step):
        require(step not in seen, "duplicate " + step)
        seen.append(step)

    def shell(step, hold=None):
        cmd = shlex.join([sys.executable, "-BsES", __file__, step, c.token, c.scenario, c.base])
        return Reply(tool="Bash", args={"command": cmd}, call_id="toolu_" + step, hold=hold)

    def receipt(name):
        data = json.loads((c.work / (name + ".json")).read_text())
        fields = ("ok", "status", "delivery", "live", "stored")
        c.report[name] = {k: data[k] for k in fields if k in data}
        require(data["ok"], "failed " + name)
        if name.startswith("send"):
            require(data["live"] and data["stored"] and data["delivery"] == "physical", "send not live")
        return data

    def pane_pid(step):
        endpoint, = (c.root / "t").glob("tmux-*/ta-*")
        return int(c.tmux("list-panes", "-t", step["session_name"], "-F", "#{pane_pid}", endpoint=endpoint))

    def result(block, prior):
        step = block["tool_use_id"].removeprefix("toolu_")
        tool = SEND if step.startswith("reply") else "Bash"
        require(any(t["type"] == "tool_use" and t["name"] == tool and t["id"] == "toolu_" + step
                    for t in prior["content"]), "uncorrelated tool result")
        once("result:" + step)
        if step.startswith("reply"):
            i = int(step[-1])
            data = json.loads(block["content"][0]["text"])
            require(data["ok"] and data["live"] and data["stored"] and not data["duplicate"]
                    and data["delivery"] == "physical" and data["recipient"] == "leader", "MCP failed")
            reply_ids[i] = data["message_id"]
            c.report["mcp_reply"] = data["delivery"]
            replied[i].set()
        elif step == "hold":
            require(busy and "RELEASED" in block["content"], "worker tool was not held")
        elif step == "start":
            start, = receipt("start")["steps"]
            require(start["ok"] and start["leader_bind_ok"] and start["agent"] == "echo", "bad start")
            timing = c.report["startup"] = json.loads((c.work / "timing").read_text())
            require(0 <= timing["actual_ms"] - timing["target_ms"] < 50, "missed cold-send boundary")
            receipt("send1")
            if restart:
                c.report["start"]["pid"] = pane_pid(start)
            if busy:
                receipt("send2")
        elif step == "restart":
            data = receipt("restart")
            restart_step, = data["steps"]
            c.report["restart"]["mode"] = restart_step["mode"]
            require(restart_step["ok"] and restart_step["mode"] == "resumed"
                    and restart_step["leader_bind_ok"], "restart did not resume")
            c.report["restart"]["pid"] = pane_pid(restart_step)
            require(c.report["restart"]["pid"] != c.report["start"]["pid"], "worker not replaced")
            receipt("send2")
        else:
            require(step == "stop", "unexpected tool result")
            stop, = receipt("stop")["steps"]
            c.report["residuals"] = stop["residuals"]
            require(stop["ok"] and stop["session_closed"] and not stop["probe_degraded"]
                    and not stop["verification_degraded"] and stop["residuals"] == {
                        "owned_files": [], "processes": [], "sessions": []}, "unverified stop")
        require(not block.get("is_error"), "Claude tool error: " + step)

    def script(request):
        body = request["body"]
        headers = {k.lower(): v for k, v in request["headers"].items()}
        require(headers["host"] == f"127.0.0.1:{c.port}" and request["path"].split("?")[0] == "/v1/messages"
                and "proxy-authorization" not in headers, "off-origin model request")
        last = body["messages"][-1]
        content = json.dumps(last["content"])
        tools = {t["name"] for t in body.get("tools", [])}
        if not tools and "<tools-used-before-summary>" in content:
            return Reply(text="Test")
        require(body["model"] == MODEL and last["role"] == "user" and "Bash" in tools and all(
            MCP + name in tools for name in ("send_message", "report_result", "get_team_status")),
            "missing Claude tools or user message")
        sid = str(uuid.UUID(headers["x-claude-code-session-id"]))
        if boot in content:
            once("launch")
            sessions["leader"] = sid
            return shell("start")

        # Claude can append a queued message to the *same* user block as a tool_result.
        for block in last["content"]:
            if block["type"] == "tool_result":
                result(block, body["messages"][-2])
        if sid == sessions["leader"]:
            for i in turns:
                if answers[i] in content:
                    require("Team Agent message from echo:\\n\\n" + answers[i] in content,
                            "missing worker sender")
                    once(f"received{i}")
                    if restart and i == 1:
                        return shell("restart", replied[i])
                    if i == turns[-1]:
                        return shell("stop", replied[i])
            return Reply(text="STOPPED" if "result:stop" in seen else "SENT")

        require("Team Agent worker `echo`" in str(body["system"]) and role in str(body["system"])
                and not any(role in str(m["content"]) for m in body["messages"] if m["role"] == "user"),
                "wrong worker role placement")
        c.report["worker_role_and_mcp"] = True
        require(sessions.setdefault("worker", sid) == sid, "native session UUID changed")
        for i in turns:
            if tasks[i] in content:
                require("Team Agent message from leader:\\n\\n" + tasks[i] in content,
                        "missing leader sender")
                once(f"task{i}")
                requests[i] = request
                if restart and i == 2:
                    require(tasks[1] in str(body["messages"][:-1]), "resume lost history")
                if busy and i == 1:
                    return shell("hold")
        for i in turns:
            if i in requests and f"reply{i}" not in seen:
                once(f"reply{i}")
                return Reply(tool=SEND, args={"to": "leader", "content": answers[i]},
                             call_id=f"toolu_reply{i}", delay_ms=0)
        return Reply(text="REPLIED")

    c.wire.script = script
    c.tmux("new-session", "-d", "-x", "154", "-y", "42", "-s", "leader",
           "team-agent", "claude", "--", "--model", MODEL, "--permission-mode", "default")

    def frame():
        return c.tmux("capture-pane", "-p", "-t", "leader", check=False)

    def enter(text):
        c.tmux("send-keys", "-t", "leader", "-l", text)
        time.sleep(0.25)  # Only separate leader TUI paste from Enter; never delay a cold send.
        c.tmux("send-keys", "-t", "leader", "Enter")

    c.wait(lambda: "❯" in frame(), "Claude leader prompt", 8)
    enter(boot)
    c.wait(lambda: "result:stop" in seen and "STOPPED" in frame(), "Claude round trip")
    require("result:start" in seen and (not busy or "result:hold" in seen)
            and (not restart or "result:restart" in seen), "missing Bash result")
    for i in turns:
        require(replied[i].is_set() and f"received{i}" in seen, "missing MCP result or leader turn")
    for sender, recipient, expected in (("leader", "echo", tasks), ("echo", "leader", answers)):
        inbox = json.loads(c.call("team-agent", "inbox", recipient, "-n", "5", "--team", "current", "--json"))
        require(sorted((m["sender"], m["recipient"], m["content"]) for m in inbox["messages"])
                == [(sender, recipient, expected[i]) for i in turns], "inbox mismatch")
        if recipient == "leader":
            require({m["message_id"] for m in inbox["messages"]} == set(reply_ids.values()),
                    "MCP acknowledgement did not match the inbox")
    path, = (c.root / "h/.claude/projects").glob("*/" + sessions["worker"] + ".jsonl")
    transcript = [json.loads(line) for line in path.read_text().splitlines()]
    for i in turns:
        records = [m for m in transcript if m.get("sessionId") == sessions["worker"] and tasks[i] in str(m)]
        if busy and i == 2:
            # Mid-turn input is a native queued_command attachment, not another user record.
            require(any(m.get("attachment", {}).get("type") == "queued_command" for m in records)
                    and any(m.get("operation") == "enqueue" for m in records)
                    and any(m.get("reason") == "absorbed_mid_turn" for m in records), "busy input not queued")
            c.report["queue"] = "absorbed_mid_turn"
        else:
            require(any(m["type"] == "user" and tasks[i] in str(m["message"]) for m in records),
                    "missing native worker transcript")
    c.report["turns_verified"] = len(turns)
    first = requests[1]
    c.report["first_sse_ms"] = (first["sent_ns"] - first["at_ns"]) / 1e6
    enter("/exit")

    # tmux leaves inert socket files. Prove the servers exited before outer TemporaryDirectory cleanup.
    def closed(endpoint):
        with socket.socket(socket.AF_UNIX) as client:
            return client.connect_ex(str(endpoint)) in (errno.ECONNREFUSED, errno.ENOENT)

    sockets = [c.socket, c.root / "gate", *(c.root / "t").glob("tmux-*/*")]
    c.wait(lambda: all(closed(s) for s in sockets), "tmux sockets survived Claude exit", 8)
    c.report["live_tmux_sockets"] = 0


if __name__ == "__main__":
    drive(*sys.argv[1:])
