"""Codex leader's real shell → Team Agent → Codex worker → Team MCP → leader."""
import json
from pathlib import Path
import shlex
import socket
import subprocess
import sys
import threading
import time
import uuid

from core import require
from wire import Reply


MCP = "mcp__team_orchestrator"
TOOLS = {"get_team_status", "report_result", "send_message"}


def prepare(c):
    # Pin a catalog model with namespaced Responses tools and decline its upgrade
    # banner. No Team config, injected MCP server, provider credentials or plugins.
    home = c.root / "codex"
    c.env.update(CODEX_HOME=str(home))
    (home / "config.toml").write_text(f'''model = "gpt-5.5"
model_provider = "fixture"
check_for_update_on_startup = false
[notice.model_migrations]
"gpt-5.5" = "gpt-6-sol"
[analytics]
enabled = false
[feedback]
enabled = false
[projects.{json.dumps(str(c.work))}]
trust_level = "trusted"
[model_providers.fixture]
name = "fixture"
base_url = "{c.base}/v1"
wire_api = "responses"
supports_websockets = false
''')


def commands(token):
    return {name: ["team-agent", *args, "--team", "current", "--json"] for name, args in {
        "start": ["start", "echo", "--provider", "codex", "--model", "gpt-5.5", "--bypass", "false",
                  "--role", "ROLE" + token],
        "send1": ["send", "--detail", "echo", "TASK1" + token],
        "send2": ["send", "--detail", "echo", "TASK2" + token],
        "restart": ["restart", "echo", "--session", "preserve"],
        "stop": ["stop"],
    }.items()}


def cold(token, delay):
    """One native leader shell invocation: no second approval or model hop in the race."""
    require(Path(__file__).parent == Path.cwd().parent / "code", "cold helper requires the sandbox copy")
    argv = commands(token)
    start = subprocess.run(argv["start"], capture_output=True, timeout=55)
    t0 = time.monotonic_ns()
    if start.returncode or not json.loads(start.stdout)["ok"]:
        Path("start.json").write_bytes(start.stdout)
        raise RuntimeError("start failed")
    if delay:
        time.sleep(max(0, (t0 + delay * 1_000_000 - time.monotonic_ns()) / 1e9))
    elapsed = time.monotonic_ns() - t0
    try:
        sent = subprocess.run(argv["send1"], capture_output=True, timeout=35)
    finally:
        Path("elapsed.json").write_text(str(elapsed))
        Path("start.json").write_bytes(start.stdout)
    Path("send1.json").write_bytes(sent.stdout)
    sent.check_returncode()


def run(c):
    prepare(c)
    role, boot = "ROLE" + c.token, "BOOT" + c.token
    busy = c.scenario == "busy"
    n = 2 if busy or c.scenario == "restart" else 1
    expected = {k: shlex.join(v) + " > " + k + ".json" for k, v in commands(c.token).items()}
    delay = int(c.scenario.split("-")[1]) if c.scenario.startswith("cold-") else None
    if delay is not None:
        expected["cold"] = shlex.join([sys.executable, "-BsES", __file__, c.token, str(delay)])
    # Hold an executing worker tool, NOT a POST that Codex may cancel and
    # reissue with both user inputs before executing the original tool at all.
    expected["barrier"] = ": > busy; while [ ! -f go ]; do sleep .05; done; echo RELEASED"
    pending, received = threading.Event(), threading.Event()
    approved = c.report["approvals"] = []
    steps = c.report["steps"] = []
    sessions = c.report["sessions"] = []
    permissions, worker_pane, replies = {}, {}, {}
    workers = []

    def once(step):
        require(step not in steps, "duplicate " + step)
        steps.append(step)

    def shell(step, body, hold=None):
        require(any(t.get("name") == "exec_command" for t in body["tools"]), "native shell unavailable")
        # Nested sandbox-exec is unsupported. Request one native approval for
        # this exact fixture action. All descendants still inherit pin.sb.
        cmd = expected[step]
        permissions[cmd] = step
        return Reply(tool="exec_command", call_id=step, hold=hold, args=dict(
            cmd=cmd, yield_time_ms=60000, sandbox_permissions="require_escalated",
            justification="Run this isolated Team Agent fixture action in tmux"))

    def receipt(step):
        path = c.work / (step + ".json")
        require(path.exists() and path.stat().st_size, "missing " + step + " receipt")
        data = json.loads(path.read_text())
        fields = ("ok", "status", "live", "stored", "delivery", "message_id")
        c.report[step] = {k: data[k] for k in fields if k in data}
        require(data["ok"], "failed " + step)
        if step.startswith("send"):
            require(data["stored"] and data["live"] and data["delivery"] == "physical"
                    and data["recipient"] == "echo" and not data["duplicate"], "not delivered: " + step)
        elif step == "stop":
            stop, = data["steps"]
            c.report["stop"].update({k: stop[k] for k in ("session_closed", "probe_degraded", "verification_degraded")})
            c.report["residuals"] = stop["residuals"]
            require(stop["ok"] and stop["session_closed"] and not stop["probe_degraded"]
                    and not stop["verification_degraded"] and stop["residuals"] == {
                        "owned_files": [], "processes": [], "sessions": []}, "unclean stop")

    def worker(request, i):
        once("worker" + i)
        b = request["body"]
        inputs = b["input"]
        instructions = [json.dumps(m["content"]) for m in inputs if m.get("role") in ("developer", "system")]
        require(any(role in text and "Team Agent worker `echo`" in text and "send_message" in text
                    for text in instructions), "missing worker identity or developer role")
        require(not any(role in json.dumps(m) for m in inputs if m.get("role") == "user"), "role in user input")
        namespaces = [t for t in b["tools"] if t.get("name") == MCP]
        require(len(namespaces) == 1 and TOOLS <= {t["name"] for t in namespaces[0]["tools"]}, "missing Team MCP")
        c.report.update(developer_role=True, mcp=sorted(TOOLS))
        team = json.loads((c.work / ".team/runtime/state.json").read_text())["teams"]["current"]
        seat = team["agents"]["echo"]
        sid = seat["session_id"]
        require(sid == str(uuid.UUID(sid)) == request["headers"]["session-id"] == request["headers"]["thread-id"],
                "native session mismatch")
        sessions.append(sid)
        workers.append(seat["pane_pid"])
        if i == "2":
            require(sessions[0] == sid, "session changed")
            if busy:
                c.report["second_request_ns"] = request["at_ns"]
                require("barrier" in steps and request["at_ns"] > c.report["released_ns"],
                        "second task did not queue behind the running worker tool")
            else:
                require(workers[0] != workers[1] and any(m.get("call_id") == "reply1"
                        and m["type"] == "function_call_output" for m in inputs), "no resumed native history")
                c.report["resumed_history"] = True
        if busy and i == "1":
            worker_pane.update(endpoint=seat.get("tmux_socket") or team["tmux_socket"], target=seat["pane_id"])
            return shell("barrier", b)
        return reply(request, "1" if busy and "reply1" not in steps else i)

    def reply(request, i):
        require(i not in replies, "duplicate reply tool call")
        replies[i] = request
        return Reply(namespace=MCP, tool="send_message", args=dict(to="leader", content="ANSWER" + i + c.token),
                     call_id="reply" + i, hold=received if busy and i == "2" else None)

    def result(inputs, item):
        step = item["call_id"]
        calls = [x for x in inputs if x["type"] == "function_call" and x["call_id"] == step]
        require(len(calls) == 1, "uncorrelated tool result: " + step)
        once(step)
        output = item["output"]
        if step in ("reply1", "reply2"):
            call = calls[0]
            require(call.get("namespace") == MCP and call["name"] == "send_message"
                    and json.loads(call["arguments"]) == {"to": "leader", "content": "ANSWER" + step[-1] + c.token},
                    "wrong worker MCP call")
            data, = [json.loads(x["text"]) for x in output if x["text"].lstrip().startswith("{")]
            require(data["ok"] and data["stored"] and data["live"] and not data["duplicate"]
                    and data["recipient"] == "leader" and data["delivery"] == "physical", "MCP reply failed")
            c.report[step] = {"message_id": data["message_id"], "delivery": data["delivery"]}
            return
        require(step in approved and calls[0]["name"] == "exec_command", "unapproved shell action: " + step)
        if step == "barrier":
            require("RELEASED" in output and "released_ns" in c.report, "held tool did not finish")
        elif step == "cold":
            receipt("start")
            receipt("send1")
        else:
            receipt(step)
        require("exited with code 0" in output, "native shell failed: " + step)

    def script(request):
        b = request["body"]
        inputs = b["input"]
        last = inputs[-1]
        if last.get("role") == "user":
            # Steering can append a new user item alongside a fresh tool result.
            previous = inputs[-2]
            if previous["type"] == "function_call_output" and previous["call_id"] not in steps:
                result(inputs, previous)
            content = json.dumps(last["content"])
            if boot in content:
                once("boot")
                # Codex defers this leader's tools behind tool_search; its worker
                # must advertise all three directly (checked above).
                require(any(m.get("role") == "developer" and "team-agent" in json.dumps(m)
                            and "team_orchestrator" in json.dumps(m) for m in inputs), "leader instructions absent")
                require(any(t.get("name") == MCP or t["type"] == "tool_search" for t in b["tools"]),
                        "leader MCP discovery unavailable")
                return shell("cold" if delay is not None else "start", b)
            for i in map(str, range(1, n + 1)):
                if "TASK" + i + c.token in content and "Team Agent message from leader:" in content:
                    return worker(request, i)
                if "ANSWER" + i + c.token in content and "Team Agent message from echo:" in content:
                    once("leader" + i)
                    if i == str(n):
                        return shell("stop", b)
                    received.set()
                    return Reply(text="FIRST") if busy else shell("restart", b)
            raise RuntimeError("unexpected Codex user turn")

        require(last["type"] == "function_call_output", "unexpected Codex item")
        result(inputs, last)
        step = last["call_id"]
        if step == "start":
            return shell("send1", b)
        if step == "restart":
            return shell("send2", b)
        if busy and step == "send1":
            return shell("send2", b, pending)
        if step == "barrier":
            return reply(request, "1")
        if busy and step == "reply1" and "worker2" in steps:
            return reply(request, "2")
        return Reply(text="STOPPED" if step == "stop" else "DONE")

    c.wire.script = script
    managed = c.scenario == "leader"
    c.tmux("new-session", "-d", "-x", "360", "-y", "50", "-s", "leader", "team-agent", "codex",
           *([] if managed else ["--external-leader"]), "--", "--no-daemon", "--no-alt-screen")

    def frame(target="leader", endpoint=None):
        return c.tmux("capture-pane", "-p", "-t", target, endpoint=endpoint, check=False)

    def submit(value):
        c.tmux("send-keys", "-t", "leader", "-l", value)
        time.sleep(.25)  # Leader composer only; never between worker start and first send.
        c.tmux("send-keys", "-t", "leader", "Enter")

    def approve(view, target="leader", endpoint=None):
        if "› 1. Yes, proceed (y)" not in view or "Press enter to confirm" not in view:
            return
        question = view.rsplit("Would you like to run the following command?", 1)
        require(len(question) == 2, "unexpected approval")
        shown = question[1].split("› 1. Yes, proceed (y)", 1)[0].split("\n  $ ", 1)
        require(len(shown) == 2 and shown[1].rstrip() in permissions, "not an exact fixture command")
        step = permissions[shown[1].rstrip()]
        require((target == "leader") != (step == "barrier"), "wrong approval pane")
        if step in ("restart", "stop") and "reply" + str(1 if step == "restart" else n) not in steps:
            return
        if busy and step == "send2":
            require(pending.is_set(), "send2 before executing worker tool")
            c.report["send2_approved_ns"] = time.monotonic_ns()
        approved.append(permissions.pop(shown[1].rstrip()))
        c.tmux("send-keys", "-t", target, "Enter", endpoint=endpoint)
        time.sleep(.2)

    def done():
        if worker_pane and "released_ns" not in c.report:
            worker_view = frame(**worker_pane)
            if not (c.work / "busy").exists():
                approve(worker_view, **worker_pane)
            elif not pending.is_set():
                c.report["held_ns"] = time.monotonic_ns()
                pending.set()
            elif ("TASK2" + c.token in worker_view and "Ask Codex to do anything" in worker_view
                  and "to interrupt" in worker_view):
                # Second input has left the composer while the first tool is still running.
                require("send2" in approved and "barrier" not in steps, "not a busy submission")
                c.report["busy_input_seen"] = True
                c.report["released_ns"] = time.monotonic_ns()
                (c.work / "go").touch()
        view = frame()
        approve(view)
        return "• STOPPED" in view

    c.wait(lambda: "Ask Codex to do anything" in frame() and any(
        (c.work / ".team/runtime/mcp-handshakes").glob("*.json")), "leader composer and MCP", 12)
    leader = json.loads((c.work / ".team/runtime/state.json").read_text())["teams"]["current"]["leader_receiver"]
    require(leader["provider"] == "codex" and leader["status"] == "attached"
            and (leader["tmux_socket"] != str(c.socket)) == managed, "wrong leader binding")
    c.report["managed_leader"] = managed
    submit(boot)
    try:
        c.wait(done, "Codex round trip", 90)
    finally:
        if delay is not None and (c.work / "elapsed.json").exists():
            c.report["first_send_ms"] = int((c.work / "elapsed.json").read_text()) / 1e6
        if busy:
            (c.work / "go").touch()
            pending.set()
            received.set()

    if delay is not None:
        require(delay <= c.report["first_send_ms"] < delay + 50, "missed startup timing")
    require("stop" in steps and not permissions and len(replies) == n, "incomplete exchange")
    for i in range(1, n + 1):
        require(f"leader{i}" in steps and f"reply{i}" in steps, f"missing round trip {i}")
        r = replies[str(i)]
        c.report[f"latency_ms{i}"] = (r["sent_ns"] - r["at_ns"]) / 1e6
    for sender, recipient, prefix, key in [("leader", "echo", "TASK", "send"), ("echo", "leader", "ANSWER", "reply")]:
        inbox = json.loads(c.call("team-agent", "inbox", recipient, "-n", "3", "--team", "current", "--json"))
        ids = [c.report[f"{key}{i}"] for i in range(1, n + 1)]
        require(sorted((m["sender"], m["recipient"], m["content"], m["message_id"]) for m in inbox["messages"]) == [
            (sender, recipient, f"{prefix}{i}" + c.token, entry["message_id"])
            for i, entry in enumerate(ids, 1)], "missing or duplicate inbox message: " + recipient)
    submit("/exit")
    c.wait(lambda: not frame(), "native leader exit", 8)
    # tmux leaves a socket inode even after normal server exit. Check for
    # listeners before Case.close or the parent can clean up any fixture.
    for path in [c.socket, c.root / "gate", *(c.root / "t").glob("tmux-*/*")]:
        with socket.socket(socket.AF_UNIX) as probe:
            try:
                probe.connect(str(path))
            except (ConnectionRefusedError, FileNotFoundError):
                continue
            raise RuntimeError("live tmux socket after stop")
    c.report["live_tmux_sockets"] = 0


if __name__ == "__main__":
    cold(sys.argv[1], int(sys.argv[2]))
