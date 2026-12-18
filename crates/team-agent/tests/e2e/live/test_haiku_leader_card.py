"""Pre-release card H0: a fresh claude-haiku-5-5 Leader runs a whole team lifecycle.

Run on the release candidate, with logged-in Claude, Pi and Codex on PATH:
    python3 test_haiku_leader_card.py --live /path/to/release/team-agent
The Leader opens in an outer tmux server whose global environment carries nine
old Team Agent identity keys, in a sandbox that already holds a stopped and a
crashed team. The harness only pastes goals, accepts provider startup dialogs
and observes. Every verdict comes from receipts, state, inboxes, events, panes,
environments and the process table, never from the Leader's own report. A
missing login, model or handshake is a failure, not a skip.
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

from test_initial_terminal_live import check


def wait(probe, reason, seconds=600):
    # Model turns are slow; poll only artifacts, never repeat an action.
    deadline = monotonic() + seconds
    while monotonic() < deadline:
        try:
            result = probe()
            if result:
                return result
        except (FileNotFoundError, KeyError, ValueError):
            pass
        sleep(1)
    raise TimeoutError(reason)


POLLUTION = dict(TEAM_AGENT_CALLER_PROVIDER="claude", TEAM_AGENT_CALLER_PANE_ID="%1",
                 TEAM_AGENT_CALLER_TMUX_ENDPOINT="/tmp/retired-tmux.sock", TEAM_AGENT_ID="opus-dev",
                 TEAM_AGENT_AGENT_ID="opus-dev", TEAM_AGENT_OWNER_TEAM_ID="old-team",
                 TEAM_AGENT_WORKSPACE="/tmp/retired-workspace", TEAM_AGENT_AUTH_MODE="subscription",
                 TEAM_AGENT_LEADER_BYPASS="0")
IDENTITY = re.compile(r"\bTEAM_AGENT_(CALLER_\w+|LEADER_\w+|ID|AGENT_ID|OWNER_TEAM_ID|TEAM_ID|WORKSPACE|AUTH_MODE)=")
SEATS = ("w-claude", "w-pi", "w-codex")


def test_haiku_leader_card(root, binary, pi_model, codex_model):
    work, tmp = root / "work", root / "tmp"
    for path in (work, tmp):
        path.mkdir(mode=0o700)
    bindir = root / "bin"
    bindir.mkdir()
    (bindir / "team-agent").symlink_to(binary)
    # Provider logins live in the real HOME; tmux, temp files and the workspace do not.
    env = dict(HOME=str(Path.home()), USER=os.environ["USER"], PATH=f'{bindir}:{os.environ["PATH"]}',
               LANG="en_US.UTF-8", SHELL="/bin/sh", TERM="xterm-256color", TMPDIR=str(tmp), TMUX_TMPDIR=str(tmp))
    for key in ("CODEX_HOME", "PI_CODING_AGENT_DIR"):
        if key in os.environ:
            env[key] = os.environ[key]
    outer = root / "outer.sock"
    state = work / ".team/runtime/state.json"

    def run(*args, extra=None, required=True, timeout=120):
        done = subprocess.run(args, cwd=work, env=env | (extra or {}), capture_output=True, text=True,
                              timeout=timeout)
        check(done.returncode == 0 or not required, f"{args}: {done.stdout}{done.stderr}")
        return done.stdout.strip()

    def tm(*args, **kw):
        return run("tmux", "-S", str(outer), *args, **kw)

    def ta(*args):
        return json.loads(run("team-agent", *args, "--workspace", str(work), "--json", required=False))

    version = json.loads((Path(__file__).resolve().parents[5] / "package.json").read_text())["version"]
    check(run("team-agent", "--version") == f"team-agent {version}", "candidate is not the packaged version")
    evidence = None  # defined once the Leader pane exists
    try:
        # The outer server starts polluted; every pane it opens inherits the nine keys.
        tm("-f", "/dev/null", "new-session", "-d", "-x", "260", "-y", "70", "-s", "outer", "-c", str(work),
           "sleep 3600", extra=POLLUTION)
        inherited = {line.split("=")[0] for line in tm("show-environment", "-g").splitlines()}
        check(set(POLLUTION) <= inherited, "outer server is not polluted")
        global_env = tm("show-environment", "-g")
        history_script = ("team-agent start retired --team archive --provider fake --model fake --json > h1.json"
                          " && team-agent stop --team archive --json > h2.json"
                          " && team-agent start lost --team wreck --provider fake --model fake --json > h3.json"
                          " && touch history.ok; exec sleep 3600")
        tm("new-window", "-d", "-c", str(work), "/bin/sh", "-c", history_script)
        wait(lambda: (work / "history.ok").exists(), "history teams not created")
        wreck = json.loads(state.read_text())["teams"]["wreck"]
        run("tmux", "-S", wreck["tmux_socket"], "kill-server")  # crashed: the team record stays running
        history = {k: v for k, v in json.loads(state.read_text())["teams"].items() if k in ("archive", "wreck")}

        leader = tm("new-window", "-P", "-F", "#{pane_id}", "-c", str(work),
                    "team-agent claude -- --model claude-haiku-5-5 --dangerously-skip-permissions")

        def screen():
            return tm("capture-pane", "-p", "-t", leader, "-S", "-300", required=False)

        def accept_dialogs():
            # Answer only a provider startup dialog that is the live screen.
            tail = "\n".join(screen().splitlines()[-15:])
            if "Yes, I trust this folder" in tail:
                tm("send-keys", "-t", leader, "Enter")
                return False
            if "Yes, I accept" in tail:
                tm("send-keys", "-t", leader, "Down", "Enter")
                return False
            return re.search(r"^[\s│]*[>❯]", tail, re.M) is not None

        wait(accept_dialogs, "leader never reached its prompt")

        def idle():
            # The Leader is idle with an empty input box: no turn running, no delivery waiting for its Enter.
            lines = screen().splitlines()
            rules = [i for i, line in enumerate(lines) if line.startswith("────")]
            if len(rules) < 2:
                return False
            typed = "".join(lines[rules[-2] + 1:rules[-1]]).replace("❯", "").strip()
            return not typed and "to interrupt" not in "\n".join(lines[max(0, rules[-2] - 6):rules[-2]])

        def goal(text):
            # A goal pasted beside an unsubmitted teammate delivery would be read as that teammate's request.
            wait(lambda: idle() and (sleep(3) or idle()), "leader prompt never settled")
            tm("set-buffer", "-b", "goal", text)
            tm("paste-buffer", "-p", "-d", "-b", "goal", "-t", leader)
            tm("send-keys", "-t", leader, "Enter")

        def team_key():
            teams = json.loads(state.read_text())["teams"]
            keys = [k for k, t in teams.items() if set(SEATS) <= set(t.get("agents") or {})]
            return keys[0] if len(keys) == 1 else None

        def running(team, seats):
            rows = json.loads(state.read_text())["teams"][team]["agents"]
            return all(rows.get(s, {}).get("status") == "running" for s in seats)

        def one_pane_each(team, seats):
            # Contract seats (Codex) live outside the team session and are tracked by their runtime.
            node = json.loads(state.read_text())["teams"][team]
            names = run("tmux", "-S", node["tmux_socket"], "list-panes", "-a", "-F", "#{window_name}",
                        required=False).split()
            return all(names.count(s) == 1 for s in seats if s != "w-codex")

        def no_identity_env(team, seats):
            rows = json.loads(state.read_text())["teams"][team]["agents"]
            for seat in seats:
                pid = rows[seat].get("pane_pid")
                if pid:
                    proc = run("ps", "eww", "-o", "command=", "-p", str(pid), required=False)
                    check(not IDENTITY.search(proc), f"{seat} carries a framework identity key")

        def replied(team, seat, marker):
            box = ta("inbox", "leader", "--team", team)
            hits = [m for m in box.get("messages", []) if marker in m["content"]]
            return len(hits) == 1 and hits[0]["sender"] == seat and marker in screen()

        def ask_markers(team, seats, tag):
            markers = {s: f"H0-{tag}-{s}-{secrets.token_hex(4).upper()}" for s in seats}
            goal("Right now, separately ask each teammate to send you back exactly one line: "
                 + "; ".join(f"{s} sends {m}" for s, m in markers.items())
                 + ". Use team-agent send, then tell me what each one said.")
            for seat, marker in markers.items():
                wait(lambda: replied(team, seat, marker), f"{seat} reply {marker} missing")
            return markers

        def evidence():
            # Printed for the operator when a checkpoint times out; the card still fails.
            print("leader screen:", "\n".join(screen().splitlines()[-120:]))
            log = work / ".team/logs/events.jsonl"
            lines = log.read_text().splitlines()[-40:] if log.exists() else []
            events = [json.loads(line) for line in lines if line.startswith("{")]
            print("events:", [(e.get("event"), e.get("agent_id"), e.get("reason") or e.get("error")) for e in events])
            teams = json.loads(state.read_text())["teams"] if state.exists() else {}
            for key, node in teams.items():
                rows = node.get("agents") or {}
                print("team", key, node.get("status"), {k: (v.get("status"), v.get("pane_id"), v.get("reason"))
                                                        for k, v in rows.items()})
                if key in ("archive", "wreck"):
                    continue
                print("leader inbox:", [(m["sender"], m["content"][:80])
                                        for m in ta("inbox", "leader", "--team", key).get("messages", [])])
                for seat, row in rows.items():
                    if row.get("pane_id") and node.get("tmux_socket"):
                        print("seat screen", seat, run("tmux", "-S", node["tmux_socket"], "capture-pane", "-p", "-t",
                                                       row["pane_id"], "-S", "-40", required=False)[-2000:])

        def tree(pid):
            children = {}
            for line in run("ps", "-axo", "pid=,ppid=").splitlines():
                child, parent = map(int, line.split())
                children.setdefault(parent, []).append(child)
            found = [pid]
            for p in found:
                found.extend(children.get(p, []))
            return set(found)

        def bound_servers(team, seats):
            # Every tool server of the seat's current provider started already bound to that seat.
            events = [json.loads(line) for line in (work / ".team/logs/events.jsonl").read_text().splitlines()
                      if line.startswith("{")]
            rows = json.loads(state.read_text())["teams"][team]["agents"]
            for seat in seats:
                if seat == "w-codex":
                    continue  # contract seats record their own connection stages
                mine = tree(int(rows[seat]["pane_pid"]))
                started = [e for e in events if e.get("event") == "mcp.server_started"
                           and (e.get("pid") in mine or e.get("ppid") in mine)]
                check(started and all(e.get("agent_id") == seat and e.get("owner_team_id") == team
                                      and not e.get("hint") for e in started), f"{seat} tool server unbound: {started}")

        goal(f"Build a small team: w-claude uses provider claude with model claude-haiku-5-5, w-pi uses provider pi "
             f"with model {pi_model}, w-codex uses provider codex with model {codex_model}. All skip permission "
             "prompts. Give each only a standing role; do not assign any work yet.")
        wait(lambda: (team := team_key()) and running(team, SEATS), "checkpoint 1: three running seats")
        team = team_key()
        check(one_pane_each(team, SEATS), "checkpoint 1: one pane per seat")
        no_identity_env(team, SEATS)
        check(tm("show-environment", "-g") == global_env, "checkpoint 1: outer global environment changed")
        print("checkpoint 1", team)

        ask_markers(team, SEATS, "first")
        bound_servers(team, SEATS)
        print("checkpoint 2")

        goal("Add one more teammate w-late on provider claude with model claude-haiku-5-5, skipping permission "
             "prompts, with only a standing role.")
        wait(lambda: running(team, ("w-late",)), "checkpoint 3: w-late not running")
        ask_markers(team, ("w-late",), "added")
        bound_servers(team, ("w-late",))
        print("checkpoint 3")

        before = json.loads(state.read_text())["teams"][team]["agents"]["w-pi"]["pane_id"]
        goal("Restart only w-pi. When that is done, restart the whole team.")
        all_seats = SEATS + ("w-late",)
        wait(lambda: json.loads(state.read_text())["teams"][team]["agents"]["w-pi"]["pane_id"] != before
             and running(team, all_seats), "checkpoint 4: restarts did not complete")
        ask_markers(team, all_seats, "restarted")
        check(one_pane_each(team, all_seats), "checkpoint 4: duplicate panes after restart")
        bound_servers(team, all_seats)
        print("checkpoint 4")

        goal("Check the team status and run a diagnosis.")
        doctor = ta("doctor", "--team", team)
        check(doctor.get("ok") and all(link["status"] == "PASS" for link in doctor["links"]), f"doctor {doctor}")
        check(running(team, all_seats), "checkpoint 5: status")
        rows = json.loads(state.read_text())["teams"][team]["agents"]
        print("checkpoint 5", [(link["id"], link["status"]) for link in doctor["links"]],
              {s: (rows[s].get("provider"), bool(rows[s].get("mcp_config"))) for s in all_seats})

        goal("That is all for today. Shut the team down completely.")
        wait(lambda: json.loads(state.read_text())["teams"][team].get("status") == "shutdown",
             "checkpoint 6: team not shut down")
        node = json.loads(state.read_text())["teams"][team]
        endpoint = ("tmux", "-S", node["tmux_socket"])
        sessions = run(*endpoint, "list-sessions", "-F", "#{session_name}", required=False).split()
        # The Leader's own session shares the workspace server and is spared; no team session remains.
        check(all(s.startswith("team-agent-leader-") for s in sessions), f"checkpoint 6: team sessions remain {sessions}")
        table = [line.split(None, 2) for line in run("ps", "-axww", "-o", "pid=,ppid=,command=").splitlines()]
        operator = {int(pid) for pid in tm("list-panes", "-a", "-F", "#{pane_pid}").split()}
        spared = [line.split() for line in run(*endpoint, "list-panes", "-a", "-F", "#{session_name} #{pane_pid}",
                                               required=False).splitlines()]
        spared = {int(pid) for name, pid in spared if name.startswith("team-agent-leader-")}
        operator |= spared | {int(row[1]) for row in table if len(row) == 3 and int(row[0]) in spared}
        grown = True
        while grown:  # the outer panes and everything below them belong to the operator and the Leader
            size = len(operator)
            operator |= {int(row[0]) for row in table if len(row) == 3 and int(row[1]) in operator}
            grown = len(operator) != size
        # Seat programs, tool servers and start waiters all name the sandbox (workspace or private sockets).
        procs = [row for row in table if len(row) == 3 and str(root) in row[2] and int(row[0]) not in operator
                 and not row[2].startswith(f"tmux -S {outer}")]
        check(not procs, f"checkpoint 6: residual processes {procs}")
        check(leader in tm("list-panes", "-a", "-F", "#{pane_id}"), "checkpoint 6: leader pane gone")
        check(tm("show-environment", "-g") == global_env, "checkpoint 6: outer global environment changed")
        after = json.loads(state.read_text())["teams"]
        check(all(after[k] == v for k, v in history.items()), "checkpoint 6: history records changed")
        print("PASS H0", version, team)
    except TimeoutError:
        if evidence:
            evidence()
        raise
    finally:
        for endpoint in [outer, *tmp.glob("tmux-*/*")]:
            if endpoint.is_socket():
                subprocess.run(["tmux", "-S", str(endpoint), "kill-server"], env=env, capture_output=True)
        # Let the providers of killed panes exit before the sandbox is removed.
        wait(lambda: str(root) not in run("ps", "-axww", "-o", "command=", required=False), "sandbox processes", 30)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", required=True, action="store_true")
    parser.add_argument("binary", type=Path)
    parser.add_argument("--pi-model", default="openai-codex/gpt-6.3-astra")
    parser.add_argument("--codex-model", default="gpt-6.3-astra")
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="ta-h0-", dir="/tmp") as private:
        test_haiku_leader_card(Path(private).resolve(), options.binary.resolve(strict=True), options.pi_model, options.codex_model)
