"""Run with `python3 test_pane_reuse.py /path/to/team-agent [--case crashed]` (no model login).

Only the provider is a stand-in. The CLI creates the old teams and either stops
them or loses their private tmux server without a stop, keeps the state, and
launches the new worker on the same private endpoint.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile

from test_initial_terminal_live import check, wait


# Read the requests inside the actual provider process tree. No identity hints.
PROVIDER = r'''#!/bin/sh
if [ "$1" = --version ]; then echo '2.1.322 (Claude Code)'; exit; fi
printf 'Claude Code\n────────────────────────────────────────\n❯ \n────────────────────────────────────────\n'
while [ ! -f "$HOME/go" ]; do sleep 0.1; done
team-agent mcp-server --workspace . > "$HOME/rpc" <<'RPC'
{"jsonrpc":"2.0","id":1,"method":"tools/list"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"send_message","arguments":{"to":"leader","content":"hello"}}}
RPC
team-agent send leader hello-cli --json > "$HOME/cli"
echo $? > "$HOME/exit.tmp"
mv "$HOME/exit.tmp" "$HOME/exit"
exec cat
'''

LEADER = r'''
set -e
trap 'touch "$HOME/failed"; exec cat' EXIT
for team in archive zeta; do
    team-agent start retired --provider fake --model fake --team "$team" --json
    if [ "$CASE" = crashed ]; then
        touch "$HOME/crash-$team"
        while [ ! -f "$HOME/crashed-$team" ]; do sleep 0.1; done
    else
        team-agent stop --team "$team" --json
    fi
done
team-agent start fresh --team middle --provider claude --model claude-haiku-5-5 --bypass false --json
stty -echo
touch "$HOME/ready"
trap - EXIT
exec cat
'''


def test_pane_reuse(root, binary, case):
    home, workspace, tmp = root / "home", root / "work", root / "tmp"
    for path in (home, workspace, tmp):
        path.mkdir(mode=0o700)
    provider = home / "claude"
    provider.write_text(PROVIDER)
    provider.chmod(0o700)
    (home / "team-agent").symlink_to(binary)
    socket = root / "leader.sock"
    env = dict(PATH=f'{home}:{os.environ["PATH"]}', HOME=str(home), USER=os.environ["USER"],
               TMPDIR=str(tmp), TMUX_TMPDIR=str(tmp), XDG_CONFIG_HOME=str(home / "config"),
               LANG="en_US.UTF-8", SHELL="/bin/sh", TERM="xterm-256color", CASE=case)

    def call(*args, required=True):
        return subprocess.run(args, cwd=workspace, env=env, capture_output=True, text=True,
                              check=required, timeout=30).stdout.strip()

    repo = Path(__file__).resolve().parents[5]
    version = json.loads((repo / "package.json").read_text())["version"]
    check(call("team-agent", "--version") == f"team-agent {version}", "binary/package mismatch")
    tmux = ["tmux", "-S", str(socket)]
    state = workspace / ".team/runtime/state.json"

    def screen():
        return call(*tmux, "capture-pane", "-p", "-S", "-150")

    def completed(name):
        if (home / "failed").exists():
            raise RuntimeError(screen())
        return (home / name).exists()

    def crash_when_asked():
        # Lose the private server, not the team: its records stay running.
        for team in ("archive", "zeta"):
            if (home / f"crash-{team}").exists() and not (home / f"crashed-{team}").exists():
                endpoint = json.loads(state.read_text())["teams"][team]["tmux_socket"]
                call("tmux", "-S", endpoint, "kill-server")
                (home / f"crashed-{team}").touch()
        return completed("ready")

    try:
        call(*tmux, "-f", "/dev/null", "new-session", "-d", "-x", "240", "-y", "50",
             "/bin/sh", "-c", LEADER)
        wait(crash_when_asked, "fresh worker was not started")
        teams = json.loads(state.read_text())["teams"]
        current = teams["middle"]
        active = current["agents"]["fresh"]
        check(active["status"] == "running", "new worker not running")
        for key in ("archive", "zeta"):
            old = teams[key]
            retired = old["agents"]["retired"]
            if case == "crashed":
                check(old.get("status") != "shutdown" and retired["status"] == "running", key)
            else:
                check(old["status"] == "shutdown" and retired["status"] == "stopped", key)
            check(old["tmux_socket"] == current["tmux_socket"] and retired["pane_id"] == active["pane_id"],
                  f'no reuse: {key} {retired["pane_id"]} -> {active["pane_id"]}')
            check(retired["pane_pid"] != active["pane_pid"], "pane process was not replaced")
            try:
                os.kill(retired["pane_pid"], 0)
            except ProcessLookupError:
                pass
            else:
                raise RuntimeError("old pane process still exists")
            print(key, retired["status"], retired["pane_id"], retired["pane_pid"], "->", active["pane_pid"])
        (home / "go").touch()
        wait(lambda: completed("exit"), "worker stopped before both sends")
        replies = [json.loads(line) for line in (home / "rpc").read_text().splitlines()]
        check(any(t["name"] == "send_message" for t in replies[0]["result"]["tools"]), "no catalog")
        rpc = replies[1]["result"]
        cli = json.loads((home / "cli").read_text())
        code = int((home / "exit").read_text())
        check(not rpc["isError"] and code == 0 and cli["ok"], f"MCP {rpc}; CLI exit={code} {cli}")
        receipt = json.loads(rpc["content"][0]["text"])
        check(receipt["status"] == cli["status"] == "sent", "stored only")
        check(receipt["message_id"] != cli["message_id"], "shared receipt")
        inbox = json.loads(call("team-agent", "inbox", "leader", "--team", "middle", "--json"))
        for body, sent in (("hello", receipt), ("hello-cli", cli)):
            rows = [m for m in inbox["messages"] if m["content"] == body]
            check(len(rows) == 1 and rows[0]["sender"] == "fresh" and rows[0]["team"] == "middle"
                  and rows[0]["message_id"] == sent["message_id"], f"bad delivery: {rows}")
        wait(lambda: "hello-cli" in screen().splitlines(), "leader did not see the second send")
        lines = screen().splitlines()
        check(lines.count("Team Agent message from fresh:") == 2 and lines.count("hello") == 1
              and lines.count("hello-cli") == 1, "leader did not receive both messages once")
        after = json.loads(state.read_text())["teams"]
        for key in ("archive", "zeta"):
            check(after[key] == teams[key], f"history changed: {key}")
            old_box = json.loads(call("team-agent", "inbox", "leader", "--team", key, "--json"))
            check(not old_box["messages"], f"message leaked into {key}")
        print("PASS", version, case, "fresh worker replied via MCP and CLI")
    finally:
        for endpoint in [socket, *tmp.glob("tmux-*/ta-*")]:
            if endpoint.is_socket() and endpoint.resolve().is_relative_to(root):
                call("tmux", "-S", str(endpoint), "kill-server", required=False)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--case", choices=["stopped", "crashed"], default="stopped")
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="ta-reuse-", dir="/tmp") as private:
        test_pane_reuse(Path(private).resolve(), options.binary.resolve(strict=True), options.case)
