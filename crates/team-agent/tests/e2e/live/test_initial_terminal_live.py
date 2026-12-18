"""Opt-in, operator-supervised initial-terminal round trip with a real Codex seat.

Put the candidate and the authenticated public wrappers first on PATH. Run e.g.
python3 test_initial_terminal_live.py --live --leader agy --case global
in a separate terminal. Approve only the printed commands in the private pane.
No automatic trust/permission responses; missing login or handshake is not a pass.
"""
import argparse
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import tempfile
from time import monotonic, sleep


def check(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def wait(probe, reason):
    deadline = monotonic() + 180
    while monotonic() < deadline:
        try:
            result = probe()
            if result:
                return result
        except (FileNotFoundError, json.JSONDecodeError):
            pass
        sleep(0.25)  # Private files and terminal frames only, never repeat an action.
    raise TimeoutError(reason)


def test_initial_terminal(root, leader, case):
    socket = root / "initial.sock"
    home = root / "home"
    home.mkdir(mode=0o700)
    tmp = root / "tmp"
    tmp.mkdir(mode=0o700)
    env = dict(HOME=str(home), PATH=os.environ["PATH"], USER=os.environ["USER"],
               LANG="en_US.UTF-8", SHELL="/bin/sh", TERM="xterm-256color",
               TMPDIR=str(tmp), TMUX_TMPDIR=str(tmp))
    for key in ("CODEX_HOME", "CODEX_PROXY_ENV", "PI_CODING_AGENT_DIR"):
        if key in os.environ:
            env[key] = os.environ[key]
    seed = dict(TEAM_AGENT_CALLER_PROVIDER="claude", TEAM_AGENT_CALLER_PANE_ID="%1",
                TEAM_AGENT_CALLER_TMUX_ENDPOINT=str(socket), TEAM_AGENT_ID="opus-dev",
                TEAM_AGENT_AGENT_ID="opus-dev", TEAM_AGENT_OWNER_TEAM_ID="old-team",
                TEAM_AGENT_WORKSPACE=str(root / "retired"), TEAM_AGENT_AUTH_MODE="subscription",
                TEAM_AGENT_LEADER_BYPASS="0")
    if case in ("clean", "reboot"):
        seed = {}
    elif case == "partial":
        seed = {"TEAM_AGENT_CALLER_PROVIDER": "claude"}
    elif case == "leader":
        seed = dict(TEAM_AGENT_LEADER_PROVIDER="pi", TEAM_AGENT_LEADER_PANE_ID="%1",
                    TEAM_AGENT_LEADER_SESSION_UUID="obsolete", TEAM_AGENT_TEAM_ID="old-team")
    tmux = ["tmux", "-S", str(socket)]

    def call(*args, launch=False, check_exit=True):
        options = env | seed if launch and case != "upstream" else env
        return subprocess.run(args, cwd=root, env=options, capture_output=True, text=True,
                              check=check_exit, timeout=60).stdout.strip()

    def card(instruction, receipt):
        print(instruction, flush=True)
        input("After checking the private pane, press Enter to send this card: ")
        call(*tmux, "set-buffer", "-b", "card", instruction)
        call(*tmux, "paste-buffer", "-p", "-d", "-b", "card", "-t", "%9")
        call(*tmux, "send-keys", "-t", "%9", "Enter")
        return wait(lambda: json.loads((root / receipt).read_text()), receipt)

    team = "song-build"
    worker = "vocal-sound-eng"
    scope = f"--team {team} --workspace ."
    version = json.loads((Path(__file__).resolve().parents[5] / "package.json").read_text())["version"]
    check(call("team-agent", "--version") == f"team-agent {version}", "PATH candidate mismatch")

    def fresh_server(name):
        call(*tmux, "-f", "/dev/null", "new-session", "-d", "-x", "260", "-y", "65",
             "-s", name, "-c", str(root), "sleep 1800", launch=True)
        for n in range(1, 9):
            pane = call(*tmux, "new-window", "-d", "-P", "-F", "#{pane_id}", "sleep 1800")
            check(pane == f"%{n}", "private pane numbering")
            call(*tmux, "kill-pane", "-t", pane)

    def crashed_history():
        # Lead a team from %9, then lose the outer server without a stop.
        fresh_server("before")
        old = call(*tmux, "new-window", "-P", "-F", "#{pane_id}", "-c", str(root), "/bin/sh", "-c",
                   "team-agent start old-seat --team old-team --workspace . --provider fake --model fake"
                   " --json > old.json; exec sleep 1800")
        check(old == "%9", "history pane numbering")
        wait(lambda: json.loads((root / "old.json").read_text())["ok"], "history team not created")
        record = json.loads((root / ".team/runtime/state.json").read_text())["teams"]["old-team"]
        check(record["leader_receiver"]["pane_id"] == old, "history leader not bound to %9")
        call(*tmux, "kill-server")
        return record

    try:
        history = crashed_history() if case == "reboot" else None
        fresh_server("initial")
        extra = [arg for k, v in seed.items() for arg in ("-e", f"{k}={v}")] if case == "upstream" else []
        launch = """env | awk -F= '/^TEAM_AGENT_/ {print $1}' > inherited; exec "$1" """
        pane = call(*tmux, "new-window", "-P", "-F", "#{pane_id}", "-c", str(root),
                    *extra, "/bin/sh", "-c", launch, "initial", leader)
        check(pane == "%9", "not a fresh terminal")
        wait(lambda: (root / "inherited").exists(), "startup failed")
        print(f"Observe only: tmux -S {socket} attach -t initial", flush=True)
        start = card(f"Use your native shell. Do not set or remove variables, claim, retry or poll. "
                     f"First run team-agent --version > version. Only if it says team-agent {version}, run:\n"
                     f'team-agent start {worker} {scope} --provider codex --model gpt-6.2-astra --bypass true '
                     '--role "Reply once with the supplied marker." --json > start.json', "start.json")
        check(set((root / "inherited").read_text().splitlines()) == set(seed), "unexpected inherited keys")
        check((root / "version").read_text().strip() == f"team-agent {version}", "wrong native binary")
        check(start["ok"], "initial start rejected")
        runtime = root / ".team/runtime"
        row = json.loads((runtime / "state.json").read_text())["teams"][team]
        check(row["team_owner"]["pane_id"] == row["leader_receiver"]["pane_id"] == pane
              and Path(row["leader_receiver"]["tmux_socket"]).resolve() == socket
              and not row.get("parent_team_key"), "misbound owner or receiver")
        check(row["agents"][worker]["status"] == "running", "worker not running")
        wait(lambda: any((runtime / "mcp-handshakes").glob("*.json")), "no native MCP handshake")
        marker = secrets.token_hex(8).upper()
        sent = card("Use your native shell exactly once, without changing the environment. "
                    "Only after an incoming message, answer here with RECEIVED: and its exact content.\n"
                    f'team-agent send {worker} "Reply once via send_message to leader with only {marker}" '
                    f'{scope} --detail --json > send.json', "send.json")
        check(sent["ok"] and sent["live"] and sent["stored"], "not delivered live")
        pattern = rf"Team Agent message from {worker}:\s*{marker}.*?RECEIVED:\s*{marker}"
        wait(lambda: re.search(pattern, call(*tmux, "capture-pane", "-t", pane, "-p", "-S", "-120"), re.S),
             "no actual incoming reply and follow-up turn")
        for seat, sender in ((worker, "leader"), ("leader", worker)):
            box = json.loads(call("team-agent", "inbox", seat, "--team", team, "--workspace", ".", "--json"))
            hits = [r for r in box["messages"] if marker in r["content"] and r["sender"] == sender
                    and r["recipient"] == seat]
            check(len(hits) == 1, f"incorrect or duplicate delivery to {seat}")
        doctor = card(f"Run once: team-agent doctor {scope} --json > health.json", "health.json")
        check(doctor["ok"] and any(x["id"] == "L6" and x["status"] == "PASS"
                                   for x in doctor["links"]), "return path failed")
        stopped = card(f"Run once: team-agent stop {scope} --json > stop.json", "stop.json")
        check(stopped["ok"], "stop rejected")
        check(call(*tmux, "display-message", "-p", "-t", pane, "#{pane_dead}") == "0", "leader lost")
        if history is not None:
            after = json.loads((runtime / "state.json").read_text())["teams"]["old-team"]
            check(all(after.get(k) == history.get(k) for k in ("status", "leader_receiver", "team_owner")),
                  "crashed history changed")
        print("PASS:", leader, case, pane, "native start, send, reply, doctor and stop")
    finally:
        for endpoint in [socket, *tmp.glob("tmux-*/ta-*")]:
            if endpoint.is_socket() and endpoint.resolve().is_relative_to(root):
                call("tmux", "-S", str(endpoint), "kill-server", check_exit=False)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", required=True, action="store_true")
    parser.add_argument("--leader", choices=["agy", "claude", "codex", "pi"], default="agy")
    parser.add_argument("--case", choices=["clean", "global", "upstream", "partial", "leader", "reboot"], required=True)
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="ta-initial-", dir="/tmp") as private:
        test_initial_terminal(Path(private).resolve(), options.leader, options.case)
