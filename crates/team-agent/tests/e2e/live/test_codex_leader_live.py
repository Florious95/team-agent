"""Opt-in macOS smoke test. Uses existing subscriptions; never run in CI.

    python3 test_codex_leader_live.py --live --provider pi
    python3 test_codex_leader_live.py --live --provider codex --managed
    python3 test_codex_leader_live.py --live --provider codex --managed --require-borderless

Put the candidate and native wrappers first on PATH. Set CODEX_PROXY_ENV if
your wrapper needs a configuration path outside the temporary HOME. --live
authorizes only the literal commands below, once each, not blanket approval.
The operator must approve any unexpected dialog separately; the test fails
closed rather than answering it. Uses real models and an explicitly bypassed
Pi worker. This checks one team, not a cascade through nested teams.
"""
import argparse
import fcntl
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
import time


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def wait(probe, description, seconds=180):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = probe()
        if result:
            return result
        time.sleep(0.25)  # Only terminal frames, files and process exit, never CLI polling.
    raise TimeoutError(description)


def test_codex_leader(provider=None, managed=False, require_borderless=False, polluted=False):
    if provider is None:
        from unittest import SkipTest
        raise SkipTest("requires --live and a provider")
    home = Path.home()
    root = Path(tempfile.mkdtemp(prefix="ta-codex-leader-", dir="/tmp")).resolve()
    print("isolated workspace:", root, flush=True)
    for name in ("tmp", "home", "agenda", "pi", "db", "logs"):
        (root / name).mkdir(mode=0o700)
    env = dict(PATH=os.environ["PATH"], USER=os.environ["USER"], LANG="en_US.UTF-8",
               HOME=str(root / "home"), TMPDIR=str(root / "tmp"), TMUX_TMPDIR=str(root / "tmp"),
               npm_config_offline="true",  # Don't install unrelated optional MCPs in the empty HOME.
               TEAM_AGENT_AGENDA_RUNTIME_DIR=str(root / "agenda"), SHELL="/bin/sh", TERM="xterm-256color",
               PI_CODING_AGENT_DIR=os.environ.get("PI_CODING_AGENT_DIR", str(home / ".pi/agent")),
               PI_CODING_AGENT_SESSION_DIR=str(root / "pi"),
               CODEX_HOME=os.environ.get("CODEX_HOME", str(home / ".codex")),
               CODEX_SQLITE_HOME=str(root / "db"), CODEX_LOG_DIR=str(root / "logs"))
    # Also cover children whose launch policy drops npm_config_offline.
    (root / "home/.npmrc").write_text("offline=true\n")
    if "CODEX_PROXY_ENV" in os.environ:
        env["CODEX_PROXY_ENV"] = os.environ["CODEX_PROXY_ENV"]
    if require_borderless:
        env.update(TERM="dumb", NO_COLOR="1", COLORTERM="")
    outer = str(root / "cli")
    if polluted:
        env.update(TEAM_AGENT_CALLER_PROVIDER="claude", TEAM_AGENT_CALLER_PANE_ID="%1",
                   TEAM_AGENT_CALLER_TMUX_ENDPOINT=outer, TEAM_AGENT_ID="opus-dev",
                   TEAM_AGENT_AGENT_ID="opus-dev", TEAM_AGENT_OWNER_TEAM_ID="old-team",
                   TEAM_AGENT_WORKSPACE="/old-workspace", TEAM_AGENT_AUTH_MODE="subscription",
                   TEAM_AGENT_LEADER_BYPASS="0")
    state = root / ".team/runtime/state.json"
    endpoints = {outer}

    def call(*args, check=True):
        return subprocess.run(args, cwd=root, env=env, check=check, timeout=120,
                              text=True, capture_output=True).stdout.strip()

    def team():
        try:
            return json.loads(state.read_text())["teams"]["current"]
        except (FileNotFoundError, KeyError, json.JSONDecodeError):
            return {}

    def endpoint(path):
        require(path and Path(path).resolve().is_relative_to(root), "non-private tmux endpoint")
        endpoints.add(path)
        return ["tmux", "-S", path]

    def observe(*args):
        return json.loads(call("team-agent", *args, "--workspace", str(root), "--team", "current", "--json"))

    def capture(target, pane="%0"):
        return call(*target, "capture-pane", "-p", "-S", "-70", "-t", pane, check=False)

    def submit(message):
        call(*leader, "set-buffer", "-b", "task", message)
        call(*leader, "paste-buffer", "-p", "-d", "-b", "task", "-t", "%0")
        time.sleep(0.2)
        call(*leader, "send-keys", "-t", "%0", "Enter")

    def action(command, output):
        allowed = {command}
        native = "Request one-time native approval for tmux. " if output != "context" else ""
        submit(f"Use the native shell, not MCP. {native}Run exactly once without changing the environment:\n"
               f"{command}\nEnd this turn with just DONE. Never poll. On a subsequent Team Agent message, "
               "reply in this conversation only with RECEIVED: followed by the exact code.")
        path = root / output

        def finished():
            frame = capture(leader)
            if "› 1. Yes, proceed (y)" in frame and "Press enter to confirm" in frame:
                question = frame.rsplit("Would you like to run the following command?", 1)
                require(len(question) == 2, "unexpected native dialog")
                displayed = question[1].split("› 1. Yes, proceed (y)", 1)[0].split("\n  $ ", 1)
                require(len(displayed) == 2 and displayed[1].rstrip() in allowed,
                        "not an exact pre-authorized command; no approval sent")
                allowed.remove(displayed[1].rstrip())
                call(*leader, "send-keys", "-t", "%0", "Enter")
                time.sleep(0.5)
            turn = frame.rsplit("› Use the native shell", 1)[-1]
            done = "• DONE" in turn or (output == "send.json" and "› Team Agent message from echo:" in turn)
            return path.is_file() and path.stat().st_size and done

        wait(finished, f"native command {output}")
        return path.read_text()

    def snapshot():
        # Only this test's pane trees. Never collect argv, environment or screen contents.
        panes = [row for sock in endpoints
                 for row in call(*endpoint(sock), "list-panes", "-a", "-F",
                                 "#{pane_id} #{pane_pid} #{pane_dead}", check=False).splitlines()]
        pids = {int(row.split()[1]) for row in panes} | seen
        rows = [fields for row in call("ps", "-A", "-o", "pid=,ppid=,comm=").splitlines()
                if len(fields := row.split(None, 2)) == 3]
        while True:
            children = {int(pid) for pid, parent, _ in rows if int(parent) in pids}
            if children <= pids:
                break
            pids.update(children)
        seen.update(pids)
        return {"panes": panes, "processes": [
            [int(pid), int(parent), Path(cmd.split()[0]).name] for pid, parent, cmd in rows if int(pid) in pids
        ]}

    seen = set()

    def receipt(command, name):
        if name == "stop.json":
            before = snapshot()
        data = json.loads(action(command + " --team current --json > " + name, name))
        if name == "stop.json":
            def scrub(obj):
                if isinstance(obj, dict):
                    return {k: ("[redacted]" if re.search("token|password|secret|authorization|credential", k, re.I)
                                else scrub(v)) for k, v in obj.items()}
                if isinstance(obj, list):
                    return [scrub(v) for v in obj]
                if isinstance(obj, str):
                    return obj.replace(str(root), "<workspace>").replace(str(home), "<home>").replace(env["USER"], "<user>")
                return obj

            log = Path(tempfile.mkdtemp(prefix="ta-stop-receipt-", dir="/tmp")) / name
            log.write_text(json.dumps(scrub({"before": before, "after": snapshot(), "stop": data}), indent=2))
            print("stop diagnostics:", log, flush=True)
        print(name, {k: data[k] for k in ("ok", "status", "message_id", "live", "delivery", "accepted")
                     if k in data}, flush=True)
        require(data["ok"], f"{name} failed: {data.get('blockers') or data.get('error')}")
        return data

    client = None
    try:
        print(call("team-agent", "--version"), call("codex", "--version"), provider, flush=True)
        require("--external-leader" in call("team-agent", "codex", "--help"), "missing launcher mode")
        launcher = ["team-agent", "codex"]
        if not managed:
            launcher.append("--external-leader")
        launcher += ["--", "--no-daemon", "--no-alt-screen", "-m", "gpt-6.3-astra", "-c",
                     "check_for_update_on_startup=false", "-c",
                     'projects={"' + str(root) + '"={trust_level="trusted"}}']
        if managed:
            # Use a real pty outside tmux, not a tmux pane with its context removed.
            driver = "import pty,sys; pty.spawn([sys.executable,'-c',*sys.argv[1:]])"
            start = ("import os,sys,termios;termios.tcsetwinsize(0,(56,360));"
                     "os.execvp(sys.argv[1],sys.argv[1:])")
            client = subprocess.Popen([sys.executable, "-I", "-c", driver, start, *launcher],
                                      env=env, cwd=root, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL)
        else:
            call(*endpoint(outer), "-f", "/dev/null", "new-session", "-d", "-s", "probe",
                 "-x", "360", "-y", "56", "-c", str(root), *launcher)
        receiver = wait(lambda: team().get("leader_receiver"), "Codex leader binding", 60)
        leader = endpoint(receiver["tmux_socket"])
        require(receiver["provider"] == "codex" and receiver["status"] == "attached"
                and receiver["pane_id"] == "%0" and (leader[-1] != outer) == managed, "wrong leader binding")
        wait(lambda: "Ask Codex to do anything" in capture(leader)
             and any((state.parent / "mcp-handshakes").glob("*.json")), "Codex leader MCP", 90)
        # Observe the real tool shell BEFORE launching anything. No repaired env,
        # claim-leader, copied caller tuple or shell-policy override in this run.
        keys = ["TMUX_PANE", "TEAM_AGENT_AGENDA_RUNTIME_DIR", "PI_CODING_AGENT_DIR", "CODEX_HOME"]
        blocked = ["TEAM_AGENT_" + name for name in (
            "TEAM_ID", "LEADER_PROVIDER", "LEADER_SESSION_UUID", "WORKSPACE", "OWNER_TEAM_ID",
            "CALLER_PROVIDER", "CALLER_PANE_ID", "CALLER_TMUX_ENDPOINT", "ID", "AGENT_ID",
            "AUTH_MODE", "LEADER_BYPASS", "MACHINE_FINGERPRINT")]
        probes = ['"$' + key + '"' for key in keys] + ['"${' + key + '+present}"' for key in blocked]
        context = action("(command -v team-agent; command -v pi; command -v codex; printf '%s\\n' "
                         + " ".join(probes) + ") > context", "context").splitlines()
        expected = [shutil.which(name, path=env["PATH"]) for name in ("team-agent", "pi", "codex")]
        expected.extend(["%0", *(env[key] for key in keys[1:]), *([""] * len(blocked))])
        lost = [name for name, value, actual in zip(["team-agent", "pi", "codex", *keys, *blocked], expected, context)
                if value != actual]
        if lost or len(context) != len(expected):
            submit("/exit")
            wait(lambda: not capture(leader), "native leader exit", 60)
            raise RuntimeError(f"native shell context mismatch: {lost}")

        settings = ("pi --model openai-codex/gpt-6.3-astra --effort high --bypass true"
                    if provider == "pi" else "codex --model gpt-6.3-astra")
        receipt("team-agent start echo --provider " + settings
                + " --role 'Wait for a task. Reply only via send_message to leader.'", "start.json")
        agent = team()["agents"]["echo"]
        worker = endpoint(agent.get("tmux_socket") or team()["tmux_socket"])
        pane = agent["pane_id"]
        require(worker != leader or pane != receiver["pane_id"], "worker aliases the leader")
        if provider == "pi":
            wait(lambda: len(list((state.parent / "mcp-handshakes").glob("*.json"))) >= 2, "Pi MCP")
        else:
            frame = wait(lambda: (f if "Ask Codex to do anything" in (f := capture(worker, pane)) else ""),
                         "Codex composer")
            sid = team()["agents"]["echo"].get("session_id")
            require(sid and f"\n  {sid}\n" in frame, "current Codex session not captured")
            plain = f"› Ask Codex to do anything\n\n  {sid}\n" in frame
            print("session:", sid, "borderless:", plain, "horizontal rule:", "────" in frame, flush=True)
            if require_borderless:
                require(plain, "not a borderless run")
        code = secrets.token_hex(5).upper()
        sent = receipt(f"team-agent send --detail echo 'Reply to leader via send_message with only {code}.'", "send.json")
        require(sent["stored"] and sent.get("live") and sent.get("delivery") == "physical",
                f"stored only: {sent.get('delivery_error')}")
        wait(lambda: re.search(r"› Team Agent message from echo:\s+" + code
                               + r".*?• RECEIVED:\s*" + code, capture(leader), re.S), "new Codex reply turn")
        replies = observe("inbox", "leader", "-n", "2")["messages"]
        require([(m["sender"], m["recipient"], m["content"]) for m in replies] == [("echo", "leader", code)],
                "expected one exact reply")
        print("received in TUI and inbox:", replies[0]["message_id"], code, flush=True)
        status = observe("status", "--detail")
        node, = status["nodes"]
        # Only the Codex contract seat has health evidence.
        expected_health = "normal" if provider == "codex" else "unknown"
        require(node["name"] == "echo" and node["runtime_status"] == "running" and node["health"] == expected_health,
                "unexpected worker status")
        if provider == "codex":
            seat = status["contract_seats"]["echo"]
            require(seat["mcp_binding_source"] == "NativeToolRoundtrip"
                    and seat["mcp_tools"]["send_message"] == "observed", "no native tool roundtrip")
        health = observe("doctor")
        require(health["ok"] and [(link["id"], link["status"]) for link in health["links"]]
                == [(f"L{i}", "PASS") for i in range(1, 7)], "doctor failed")
        print(f"status running/{expected_health}; doctor six PASS", flush=True)
        stopped = receipt("team-agent stop", "stop.json")["steps"][0]
        require(stopped["session_closed"] and not any(stopped["residuals"].values()), "unclean stop")
        remaining = call(*worker, "list-panes", "-a", "-F", "#{pane_id}", check=False).splitlines()
        require(pane not in remaining and capture(leader), "wrong teardown scope")
        print("worker pane closed; leader still live", flush=True)
        submit("/exit")
        wait(lambda: not capture(leader), "native leader exit", 60)
        print("leader /exit complete", flush=True)
    finally:
        # Failure cleanup never turns a red result green. Only private sockets
        # created under this workspace are in scope, never the ambient server.
        for path in (root / "tmp").glob("tmux-*/ta-*"):
            if path.is_socket():
                endpoint(str(path))
        for path in endpoints:
            call("tmux", "-S", path, "kill-server", check=False)
        if client is not None:
            client.terminate()
            client.wait(timeout=10)
        def released():
            opened = subprocess.run(["lsof", "-t", "+D", str(root)], cwd="/", env=env,
                                    capture_output=True, timeout=10)
            return opened.returncode == 1 and not opened.stdout and not opened.stderr

        wait(released, "private processes to exit", 60)
        for path in (root / "agenda").iterdir():
            require(path.suffix == ".lock" and not path.is_symlink(), "unexpected agenda residue")
            with path.open() as handle:
                fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            service = f"gui/{os.getuid()}/{path.stem}"
            require(subprocess.run(["launchctl", "print", service], capture_output=True).returncode != 0,
                    "agenda service still loaded")
        shutil.rmtree(root)
        print("private workspace released", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", action="store_true", required=True)
    parser.add_argument("--provider", choices=["pi", "codex"], required=True)
    parser.add_argument("--managed", action="store_true")
    parser.add_argument("--polluted", action="store_true", help="seed the private tmux server with a retired seat")
    parser.add_argument("--require-borderless", action="store_true")
    args = parser.parse_args()
    if sys.platform != "darwin" or (args.require_borderless and args.provider != "codex"):
        parser.error("requires macOS; --require-borderless applies only to Codex workers")
    test_codex_leader(args.provider, args.managed, args.require_borderless, args.polluted)
    print("PASS: private resources removed")
