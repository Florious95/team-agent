"""Cold Pi leader/worker exchanges, including physical MCP replies and native resume."""
import ctypes
import errno
import fcntl
import json
import os
from pathlib import Path
import shlex
import shutil
import socket
import stat
import subprocess
import sys
import threading
import time
import uuid

from core import PS, require
from wire import Reply


# Leader commands that cannot run in this sandbox without the harness's copy of ps, and why. Each use lends it
# to that one command and is reported. A seat never gets it: see keep_ps_from_seats.
LENT_PS = {
    "restart": "runs ps -axo to see whether each seat is still live before replacing it",
    "stop": "runs ps -axo to prove that no process of the team is left",
}


def lend_ps(c, name, *args):
    c.report.setdefault("leader_ps_exceptions", []).append(dict(command=name, reason=LENT_PS[name]))
    return ["/usr/bin/env", f"PATH={Path(PS).parent}:{c.env['PATH']}", *command(name, *args)]


def keep_ps_from_seats(c):
    """A restarted seat inherits the restart command's PATH. Give Pi, and all it starts, the usual one back."""
    wrapper = c.root / "bin/pi"
    wrapper.write_text(f"#!/bin/sh\nexport PATH={shlex.quote(c.env['PATH'])}\n"
                       f"exec {shlex.quote(shutil.which('pi', path=c.env['PATH']))} \"$@\"\n")
    wrapper.chmod(0o500)


def prepare(c):
    agent = c.root / "pi"
    c.env.update(PI_CODING_AGENT_DIR=str(agent), PI_OFFLINE="1")
    model = dict(id="m35-chat", name="M35", contextWindow=128000, maxTokens=4096)
    provider = dict(baseUrl=c.base + "/v1", api="openai-completions",
                    apiKey="m35-fixture-only", models=[model])
    (agent / "models.json").write_text(json.dumps({"providers": {"m35": provider}}))
    (agent / "settings.json").write_text(json.dumps(dict(
        defaultProvider="m35", defaultModel="m35-chat", defaultThinkingLevel="off", quietStartup=True)))


def command(*args):
    return ["team-agent", *args, "--team", "current", "--json"]


def start(role):
    return command("start", "echo", "--provider", "pi", "--model", "m35/m35-chat",
                   "--bypass", "false", "--role", role)


def send(task, seat="echo"):
    return command("send", "--detail", seat, task)


def fork():
    return command("agent", "fork", "echo", "--as", "twin")


def cold_send(delay, role, task, extra=()):
    """One Pi bash tool: time both commands here, without a model turn or ready probe."""
    first, second = [*start(role), *extra], send(task)
    with open("../start.json", "w") as started, open("../send1.json", "w") as sent:
        subprocess.run(first, stdout=started, check=True)
        received = time.monotonic_ns()
        if delay:
            # Darwin can coalesce a single long sleep. Approach the target by time only.
            deadline = received + delay * 1_000_000
            while (left := deadline - time.monotonic_ns()) > 0:
                time.sleep(left / 2e9)
        dispatched = time.monotonic_ns()
        result = subprocess.run(second, stdout=sent)
        Path("../delay.json").write_text(str(dispatched - received))
        result.check_returncode()


def roster(c):
    return json.loads((c.work / ".team/runtime/state.json").read_text())["teams"]["current"]


def settled(c):
    """The source transcript once its whole turn, final text included, is on disk; else None."""
    row = roster(c)["agents"]["echo"]
    if row.get("capture_state") != "captured":
        return None
    data = Path(row["rollout_path"]).read_bytes()
    if not data.endswith(b"\n"):
        return None
    last = json.loads(data.splitlines()[-1])
    message = last.get("message", {})
    return data if message.get("role") == "assistant" and "DELIVERED" in str(message["content"]) else None


def release_waiters(c, seat):
    """Live tmux clients in this seat's own pane that still wait for its release signal."""
    team = roster(c)
    pane = team["agents"][seat]["pane_id"]
    tty = c.tmux("display-message", "-p", "-t", pane, "#{pane_tty}", endpoint=team["tmux_socket"])
    rows = c.call("ps", "-ww", "-t", tty.removeprefix("/dev/"), "-o", "args=").splitlines()
    # The launching shell quotes the same words, so match the tmux client itself.
    return [r for r in rows if r.split()[1:2] == ["-S"] and " wait-for team-agent-publish-" in r]


def search_path(pid):
    """PATH in a live process's own environment, or None. ps cannot show it: Pi's process title hides the rest."""
    mib, size, data = (ctypes.c_int * 3)(1, 49, pid), ctypes.c_size_t(1 << 20), ctypes.create_string_buffer(1 << 20)
    if ctypes.CDLL(None).sysctl(mib, 3, data, ctypes.byref(size), None, 0):  # CTL_KERN, KERN_PROCARGS2
        return None
    paths = [word[5:].decode() for word in data.raw[:size.value].split(b"\0") if word.startswith(b"PATH=")]
    return paths[-1] if paths else None


def seat_ps(c, seat):
    """Every Pi and team tool process of this seat must find the machine's own setuid ps, and be refused it."""
    table = [line.split(None, 2) for line in c.call("ps", "-axo", "pid=,ppid=,comm=").splitlines()]
    family = [str(roster(c)["agents"][seat]["pane_pid"])]
    for pid in family:
        family.extend(row[0] for row in table if row[1] == pid)
    found = {}
    for pid, _, comm in table:
        name = Path(comm).name
        # A tool call's own process may end while we look; the server and Pi stay.
        if pid in family and name in ("pi", "team-agent") and (path := search_path(int(pid))):
            found.setdefault(name, set()).add(shutil.which("ps", path=path))
    require(found == {"pi": {"/bin/ps"}, "team-agent": {"/bin/ps"}}, f"seat {seat} does not find the system ps: {found}")
    require(os.stat("/bin/ps").st_mode & stat.S_ISUID, "the system ps is not setuid: this lane proves nothing")
    try:
        subprocess.run(["/bin/ps", "-p", str(os.getpid())], capture_output=True)
    except PermissionError:
        c.report.setdefault("seat_ps", {})[seat] = {**{name: "/bin/ps" for name in found}, "setuid": True, "start": "EPERM"}
        return
    raise RuntimeError("the sandbox runs the system ps: this lane proves nothing")


def native(c, tasks, seat="echo"):
    row = roster(c)["agents"][seat]
    path = Path(row["rollout_path"]).resolve()
    require(c.root / "pi/sessions" in path.parents, "non-native Pi transcript")
    header, *entries = [json.loads(line) for line in path.read_text().splitlines()]
    session = str(uuid.UUID(header["id"]))
    require(header["type"] == "session" and session == row["session_id"], "native UUID mismatch")
    users = [e["message"] for e in entries if e["type"] == "message" and e["message"]["role"] == "user"]
    require(len(users) == len(tasks) and all(t in str(m["content"]) for m, t in zip(users, tasks)),
            "missing, replayed or reordered native task")
    return session, path, row["pane_pid"]


def spawn_dir_emptied(c):
    """A stopped Pi seat's launch-environment helper exits a moment later: allow it 5 s, no more."""
    began = time.monotonic()
    while left := sorted(p.name for p in (c.root / "t").glob("team-agent-spawn-*/*")):
        waited = time.monotonic() - began
        require(waited < 5, f"spawn file residue after {waited:.2f} s: {', '.join(left)}")
        time.sleep(0.05)
    c.report["spawn_wait_s"] = round(time.monotonic() - began, 2)


def verify_exit(c, endpoint, leader_panes, dirs, worker_pid):
    # The real leader owns this server. Only the caller's original pane should remain.
    tmp = c.root / "t"
    require(list(tmp.glob("tmux-*/*")) == [endpoint], "worker socket residue")
    require(c.tmux("list-panes", "-a", "-F", "#{pane_id}:#{pane_pid}", endpoint=endpoint) == leader_panes,
            "worker pane residue")
    pids = c.call("ps", "-p", f"{os.getpid()},{worker_pid}", "-o", "pid=")
    require(pids == str(os.getpid()), "worker still running")
    # The per-uid lock namespace is shared by both senders, not a per-worker temp dir.
    locks = tmp / f"team-agent-input-{os.geteuid()}"
    require(all(d in dirs or d == locks for d in tmp.rglob("*") if d.is_dir()), "temporary directory residue")
    lockfiles = list(locks.glob("*"))
    for path in lockfiles:
        require(path.suffix == ".lock" and path.is_file(), "non-lock input residue")
        with path.open() as f:
            fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    spawn_dir_emptied(c)

    def closed(path):
        with socket.socket(socket.AF_UNIX) as probe:
            return probe.connect_ex(str(path)) in (errno.ENOENT, errno.ECONNREFUSED)

    c.tmux("send-keys", "-t", "leader", "C-d")
    c.wait(lambda: closed(endpoint) and closed(c.socket), "leader tmux still listening", 8)
    c.report["exit"] = dict(worker_alive=False, extra_temp_dirs=0, tmux_listeners=0,
                            unheld_input_locks=len(lockfiles))


def run(c):
    require(not any(c.work.iterdir()), "workspace not empty")
    prepare(c)
    busy, restart, forked = (c.scenario == s for s in ("busy", "restart", "fork"))
    if restart:
        keep_ps_from_seats(c)
    count = 2 if busy or restart or forked else 1
    delay = {"cold-0": 0, "cold-100": 100, "cold-500": 500}.get(c.scenario)
    cold = delay is not None
    require(cold or c.scenario in ("leader", "instant", "busy", "restart", "stop", "fork"), "unknown Pi case")
    role, boot = "ROLE" + c.token, "BOOT" + c.token
    tasks = ["TASK" + str(i) + c.token for i in range(1, count + 1)]
    answers = ["ANSWER" + str(i) + c.token for i in range(1, count + 1)]
    seats = ["echo", "twin"] if forked else ["echo"] * count
    held, release, replied = threading.Event(), threading.Event(), threading.Event()
    seen = c.report["steps"] = []
    c.report.update(scope="team_core", empty_workspace=True)
    deliveries, sessions, wire, source, pids = {}, [], {}, [], []

    def once(step, request):
        require(step not in seen, "duplicate " + step)
        seen.append(step)
        wire[step] = request

    def receipt(step, payload=None):
        data = json.loads(payload if payload is not None else (c.root / (step + ".json")).read_text())
        keys = ("ok", "status", "reason", "live", "delivery", "stored")
        summary = c.report[step] = {k: data[k] for k in keys if k in data}
        why = data.get("hint") or data.get("blockers") or data.get("error") or data.get("reason")
        require(data["ok"], f"failed {step}: {why}")
        if step == "fork":
            summary["backing_state"] = data["backing_state"]
            require(data["status"] == "forked" and data["backing_state"] == "verified"
                    and data["source_agent_id"] == "echo" and data["new_agent_id"] == "twin"
                    and data["source_session_id"] == sessions[0][0]
                    and data["session_id"] == data["new_session_id"] != data["source_session_id"], "unverified fork")
            return
        if step.startswith(("send", "reply")):
            recipient = "leader" if step.startswith("reply") else seats[int(step[-1]) - 1]
            require(data["recipient"] == recipient and data["stored"] and data["live"]
                    and data["delivery"] == "physical" and not data["duplicate"], "bad delivery: " + step)
            deliveries[step] = data["message_id"]
            return
        action, = data["steps"]
        summary["action_status"] = action["status"]
        require(action["ok"], "failed action: " + step)
        if step == "start":
            require(action["agent"] == "echo" and action["status"] == "created"
                    and action["leader_bind_ok"], "worker not created and bound")
        elif step == "restart":
            require(action["agents"] == ["echo"] and action["status"] == "restarted"
                    and action["leader_bind_ok"], "worker not restarted and rebound")
        else:
            require(step == "stop", "unexpected tool result")
            fields = ("probe_degraded", "verification_degraded", "session_closed", "residuals")
            summary.update({k: action[k] for k in fields})
            require(action["session_closed"] and not action["probe_degraded"]
                    and not action["verification_degraded"] and action["residuals"] == {
                        "owned_files": [], "processes": [], "sessions": []}, "unverified or partial stop")

    def script(request):
        b = request["body"]
        messages = b["messages"]
        last = messages[-1]
        calls = [t["function"]["name"] for t in b["tools"]]
        mcp = ["mcp__team_orchestrator__" + t for t in ("send_message", "report_result", "get_team_status")]
        require(request["path"] == "/v1/chat/completions" and b["model"] == "m35-chat"
                and all(calls.count(t) == 1 for t in mcp), "wrong route, model or MCP set")

        def shell(step, args, hold=None):
            require("bash" in calls, "leader shell unavailable")
            cmd = shlex.join(args)
            if step != "cold":
                cmd += f" > ../{step}.json"
            return Reply(tool="bash", args={"command": cmd}, call_id=step, hold=hold)

        # Pi may post the preceding tool result and a queued user input together.
        result = messages[-2] if last["role"] == "user" else last
        if result["role"] == "tool":
            step = result["tool_call_id"]
            once("result:" + step, request)
            if step == "cold":
                receipt("start")
                actual = int((c.root / "delay.json").read_text()) / 1e6
                c.report["start_to_send_ms"] = actual
                require(delay <= actual < delay + 25, "missed cold timing window")
                step = "send1"
            if step == "fork":
                receipt("fork")
                waiting = release_waiters(c, "twin")
                c.report["fork"]["release_waiters"] = len(waiting)
                sent = json.loads((c.root / "send2.json").read_text())
                require(not waiting, "fork reported success but twin still waits to be released; "
                        f"send: {sent.get('status')}, {sent.get('reason')}, live={sent.get('live')}")
                step = "send2"
            receipt(step, result["content"] if step.startswith("reply") else None)
            if step == "start":
                return shell("send1", send(tasks[0]))
            if step == "restart":
                replied.clear()
                return shell("send2", send(tasks[1]))
            if step == "stop":
                return Reply(text="STOPPED")
            if step.startswith("reply"):
                if restart or forked:
                    sessions.append(native(c, tasks[:len(sessions) + 1], seats[len(sessions)]))
                    c.report["native_uuids"] = [s[0] for s in sessions]
                if step == f"reply{count}" or restart or forked:
                    replied.set()
            elif busy:
                if step == "send1":
                    return shell("send2", send(tasks[1]), held)
                require(held.is_set() and "sent_ns" not in wire["worker1"], "not a busy send")
                release.set()
            if result is last:
                return Reply(text="DELIVERED")

        require(last["role"] == "user", "unexpected Pi message")
        content = json.dumps(last["content"])
        system = " ".join(str(m["content"]) for m in messages if m["role"] == "system")
        require("Team Agent" in system and "send_message" in system, "missing Team Agent instructions")
        if boot in content:
            once("launch", request)
            if cold:
                return shell("cold", [sys.executable, "-BsES", __file__, str(delay), role, tasks[0]])
            return shell("start", start(role))
        for i, task in enumerate(tasks, 1):
            if task in content:
                once(f"worker{i}", request)
                users = [m["content"] for m in messages if m["role"] == "user"]
                require(role in system and role not in str(users), "wrong role placement")
                require(users == [[dict(type="text", text="Team Agent message from leader:\n\n" + t)]
                                  for t in tasks[:i]], "polluted or reordered worker input")
                if forked and i == 2:
                    # The fork sees the source's whole exchange, tool call and result included.
                    past = wire["result:reply1"]["body"]["messages"][1:]
                    require(messages[1:len(past) + 1] == past and len(messages) == len(past) + 3
                            and messages[-2]["role"] == "assistant" and "DELIVERED" in str(messages[-2]["content"]),
                            "fork did not inherit exactly the source conversation")
                    c.report["inherited_messages"] = len(past) + 1  # this request can beat the fork receipt
                c.report.update(worker_role_and_mcp=True, mcp=mcp)
                pause = busy and i == 1
                if pause:
                    held.set()
                return Reply(tool=mcp[0], args={"to": "leader", "content": answers[i - 1]},
                             call_id=f"reply{i}", delay_ms=100 if c.scenario == "leader" else 0,
                             hold=release if pause else None)
        for i, answer in enumerate(answers, 1):
            if answer in content:
                require(last["content"] == [dict(type="text", text=f"Team Agent message from {seats[i - 1]}:\n\n" + answer)],
                        "wrong leader reply envelope")
                once(f"leader{i}", request)
                seat_ps(c, seats[i - 1])
                if i < count:
                    if restart:
                        return shell("restart", lend_ps(c, "restart", "--session", "preserve"), replied)
                    if forked:
                        # Not a readiness wait for the fork: only the source must have finished writing.
                        require(replied.wait(10), "source reply not finished")
                        replied.clear()
                        source.append(c.wait(lambda: settled(c), "source turn not on disk", 10))
                        # One shell command: the first message leaves as soon as the fork reports success.
                        both = f"{shlex.join(fork())} > ../fork.json && {shlex.join(send(tasks[1], 'twin'))} > ../send2.json"
                        return Reply(tool="bash", args={"command": both}, call_id="fork")
                    return Reply(text="RECEIVED")
                if forked:
                    pids.extend(str(roster(c)["agents"][s]["pane_pid"]) for s in seats)
                return shell("stop", lend_ps(c, "stop"), replied)
        raise RuntimeError("unexpected user turn")

    c.wire.script = script
    c.tmux("new-session", "-d", "-x", "154", "-y", "42", "-s", "leader",
           "team-agent", "pi", "--", "--model", "m35/m35-chat")

    def frame():
        return c.tmux("capture-pane", "-p", "-t", "leader", check=False)

    c.wait(lambda: "• leader" in frame(), "Pi leader prompt", 10)
    if c.scenario in ("stop", "fork"):
        tmp = c.root / "t"
        endpoint, = tmp.glob("tmux-*/*")
        panes = c.tmux("list-panes", "-a", "-F", "#{pane_id}:#{pane_pid}", endpoint=endpoint)
        dirs = {d for d in tmp.rglob("*") if d.is_dir()}
    c.tmux("send-keys", "-t", "leader", "-l", boot)
    time.sleep(0.25)  # Separate the leader's boot paste and Enter, before worker creation.
    c.tmux("send-keys", "-t", "leader", "Enter")
    c.wait(lambda: c.wire.records, "leader first POST", 6)
    if c.scenario == "stop":
        c.wait(lambda: "worker1" in seen, "worker first POST")
        worker_pid = roster(c)["agents"]["echo"]["pane_pid"]
        require(c.call("ps", "-p", str(worker_pid), "-o", "pid=") == str(worker_pid), "worker PID not live")
    c.wait(lambda: "STOPPED" in frame(), "leader final text", 90 if forked else 30)  # a stuck fork's send gives up after 60 s
    expected = {"launch", "result:stop", "result:cold" if cold else "result:start"}
    if restart:
        expected.add("result:restart")
        before, after = sessions
        require(before[:2] == after[:2] and before[2] != after[2], "restart changed UUID/path or reused PID")
    if forked:
        expected.add("result:fork")
        (origin, path, _), (child, copy, _) = sessions
        report = json.loads((c.root / "fork.json").read_text())
        header = json.loads(copy.read_text().splitlines()[0])
        require(child == report["new_session_id"] != origin and copy != path
                and Path(report["backing_path"]).resolve() == copy
                and Path(header["parentSession"]).resolve() == path, "fork is not an independent copy")
        require(path.read_bytes() == source[0], "source transcript changed")
        c.report["fork"]["source_unchanged"] = True
    for i in range(1, count + 1):
        expected.update((f"worker{i}", f"result:reply{i}", f"leader{i}"))
        if not cold and not (forked and i == 2):  # that send shares the fork's shell command
            expected.add(f"result:send{i}")
    require(len(seen) == len(expected) and set(seen) == expected, "missing or duplicate round trip")
    mail = [("leader", s, t, deliveries[f"send{i}"]) for i, (s, t) in enumerate(zip(seats, tasks), 1)]
    mail += [(s, "leader", a, deliveries[f"reply{i}"]) for i, (s, a) in enumerate(zip(seats, answers), 1)]
    for recipient in sorted({*seats, "leader"}):
        inbox = json.loads(c.call(*command("inbox", recipient, "-n", str(count + 1))))
        require([(m["sender"], m["recipient"], m["content"], m["message_id"]) for m in inbox["messages"]]
                == [m for m in mail if m[1] == recipient], "wrong ordered inbox: " + recipient)
    c.report["round_trips"] = count
    first = wire["worker1"]
    c.report["first_tool_ms"] = (first["sent_ns"] - first["at_ns"]) / 1e6
    if c.scenario == "instant":
        require(c.report["first_tool_ms"] < 100, "immediate response delayed")
    if busy:
        require(first["at_ns"] <= wire["result:send1"]["sent_ns"] < wire["result:send2"]["at_ns"]
                <= first["sent_ns"] < wire["result:reply1"]["at_ns"] <= wire["worker2"]["at_ns"],
                "busy overlap not proven")
        c.report["busy_overlap"] = True
        c.report["busy_ms"] = {
            key: (wire[step][when] - first["at_ns"]) / 1e6
            for key, step, when in (("send2_tool", "result:send1", "sent_ns"),
                                    ("send2_receipt", "result:send2", "at_ns"),
                                    ("release", "worker1", "sent_ns"),
                                    ("queued_input", "worker2", "at_ns"))
        }
    if c.scenario == "stop":
        verify_exit(c, endpoint, panes, dirs, worker_pid)
    elif forked:
        verify_exit(c, endpoint, panes, dirs, ",".join(pids))


if __name__ == "__main__":
    # Internal to the private Pi bash tool, not another public lane entry point.
    require(Path(__file__).resolve() == Path.cwd().parent / "code/pi.py", "use run.py --provider pi")
    cold_send(int(sys.argv[1]), sys.argv[2], sys.argv[3])
