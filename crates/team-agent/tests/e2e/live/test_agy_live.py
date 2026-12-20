"""Opt-in macOS live test for Antigravity (`agy`). Uses the operator's own agy wrapper and
subscription; never run in CI.

    python3 test_agy_live.py --live --phase worker
    python3 test_agy_live.py --live --phase leader
    python3 test_agy_live.py --live --phase all

Put the candidate `team-agent` first on PATH; `agy` must resolve through the operator's own
wrapper, which this test never bypasses. Before anything starts it reads the Cockpit pool and
stops if fewer than two slots are free (one seat plus the catalog probe). --live authorizes
only the commands below, once each. The test fails closed on any unexpected dialog; it never
answers a native prompt.

Phase worker: a generic leader pane (this script's own driver, no model) starts an agy teammate,
checks its owned files and launch argv, sends a task and reads the reply, binds the conversation
from the owned status row, restarts onto the same conversation, proves a second round trip,
runs doctor, stops, and proves the owned tree and the project are clean.

Phase leader: `team-agent agy` opens a managed Antigravity leader with its private agent file;
`leaders` lists it as an attributed agy leader; it starts a Pi teammate and sends it a task, and
the teammate's reply is delivered into the agy pane and the leader inbox; the leader stops the
team; after `/exit` the launcher exits 0 and leaves no live row or private agent directory.

Conversations created by the run are deleted afterwards by explicit id only.
"""
import argparse
import hashlib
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

UUID = re.compile(r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")
SETTINGS = Path.home() / ".gemini/antigravity-cli/settings.json"
LIVE_ROOT = Path(os.environ.get("M34_LIVE_ROOT", "/Volumes/nvme/ta12/m34-live"))
POOL_CAPACITY = int(os.environ.get("AGY_POOL_CAPACITY", "7"))
DRIVER = r'''
import json, os, subprocess, sys, time
from pathlib import Path
root = Path(sys.argv[1])
(root / "driver.ready").write_text(os.environ.get("TMUX_PANE", ""))
for line in sys.stdin:
    line = line.rstrip("\n")
    if line.startswith("RUN "):
        n = line[4:].strip()
        spec = json.loads((root / f"cmd-{n}.json").read_text())
        out = subprocess.run(spec, cwd=root, capture_output=True, text=True)
        (root / f"out-{n}.json").write_text(json.dumps({"rc": out.returncode, "stdout": out.stdout, "stderr": out.stderr}))
    else:
        with open(root / "leader-pane.txt", "a") as f:
            f.write(line + "\n")
'''


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def wait(probe, description, seconds=180):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = probe()
        if result:
            return result
        time.sleep(0.5)  # Terminal frames, files and process exit only.
    raise TimeoutError(description)


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest() if path.exists() else None


def pool_free():
    out = subprocess.run(["cockpit", "agy", "status", "--json"], capture_output=True, text=True, timeout=60)
    require(out.returncode == 0, f"cockpit agy status failed: {out.stderr.strip()}")
    leases = len(json.loads(out.stdout).get("leases", {}))
    return leases, POOL_CAPACITY - leases


class Run:
    def __init__(self, tag):
        LIVE_ROOT.mkdir(parents=True, exist_ok=True)
        self.root = Path(tempfile.mkdtemp(prefix=f"ws-{tag}-", dir=LIVE_ROOT)).resolve()
        (self.root / "tmp").mkdir(mode=0o700)
        (self.root / "agenda").mkdir(mode=0o700)
        self.env = dict(os.environ, TMUX_TMPDIR=str(self.root / "tmp"), TERM="xterm-256color",
                        TEAM_AGENT_AGENDA_RUNTIME_DIR=str(self.root / "agenda"), LANG="en_US.UTF-8")
        for key in [k for k in self.env if k.startswith("TEAM_AGENT_") and k != "TEAM_AGENT_AGENDA_RUNTIME_DIR"] + ["TMUX", "TMUX_PANE"]:
            self.env.pop(key, None)
        self.sockets = set()
        self.conversations = set()
        self.state = self.root / ".team/runtime/state.json"
        self.n = 0
        print("workspace:", self.root, flush=True)

    def call(self, *args, check=True, timeout=180):
        out = subprocess.run(args, cwd=self.root, env=self.env, timeout=timeout, text=True, capture_output=True)
        if check and out.returncode:
            raise RuntimeError(f"{args[:3]} rc={out.returncode}: {out.stderr.strip()[-800:]}")
        return out.stdout.strip()

    def tmux(self, socket):
        self.sockets.add(str(socket))
        return ["tmux", "-S", str(socket)]

    def capture(self, socket, pane):
        return self.call(*self.tmux(socket), "capture-pane", "-p", "-J", "-S", "-200", "-t", pane, check=False)

    def team(self):
        try:
            return json.loads(self.state.read_text())["teams"]["current"]
        except (FileNotFoundError, KeyError, json.JSONDecodeError):
            return {}

    def observe(self, *args):
        return json.loads(self.call("team-agent", *args, "--workspace", str(self.root), "--team", "current", "--json"))

    def project_entries(self):
        ignore = {".team", "tmp", "agenda", "driver.py", "driver.ready", "leader-pane.txt"}
        return sorted(p.name for p in self.root.iterdir()
                      if p.name not in ignore and not re.match(r"(cmd|out)-\d+\.json$", p.name))

    def launch_argv(self):
        """argv of this run's agy launches: the user's wrapper chain carries `--settings` naming the project."""
        rows = subprocess.run(["ps", "-A", "-ww", "-o", "pid=,args="], capture_output=True, text=True).stdout
        return [line.split(None, 1)[1] for line in rows.splitlines()
                if " --add-dir " in line and " --agent team-" in line and str(self.root) in line]

    def owned_dir(self):
        found = {re.search(r" --add-dir (\S+)", args).group(1) for args in self.launch_argv()}
        require(len(found) <= 1, f"more than one owned agy directory: {found}")
        return Path(found.pop()) if found else None

    def cleanup(self):
        for path in (self.root / "tmp").glob("tmux-*/*"):
            if path.is_socket():
                self.sockets.add(str(path))
        for socket in self.sockets:
            subprocess.run(["tmux", "-S", socket, "kill-server"], capture_output=True)
        if self.conversations:
            ids = sorted(self.conversations)
            out = subprocess.run(["agy", "conversations", "clean", "--yes", *ids], capture_output=True, text=True, timeout=180)
            print("deleted conversations:", ids, "rc", out.returncode, out.stderr.strip()[-300:], flush=True)


def generic_leader(run):
    """A plain-terminal leader: this script's driver in a private tmux pane, no model."""
    (run.root / "driver.py").write_text(DRIVER)
    outer = run.root / "tmp/outer"
    run.call(*run.tmux(outer), "-f", "/dev/null", "new-session", "-d", "-s", "probe", "-x", "220", "-y", "50",
             "-c", str(run.root), sys.executable, "-I", str(run.root / "driver.py"), str(run.root))
    wait(lambda: (run.root / "driver.ready").exists(), "driver pane", 30)

    def inside(*args, timeout=300):
        run.n += 1
        (run.root / f"cmd-{run.n}.json").write_text(json.dumps(list(args)))
        run.call(*run.tmux(outer), "send-keys", "-t", "%0", "-l", f"RUN {run.n}")
        run.call(*run.tmux(outer), "send-keys", "-t", "%0", "Enter")
        result = wait(lambda: (run.root / f"out-{run.n}.json").exists(), f"pane command {args[:3]}", timeout)
        out = json.loads((run.root / f"out-{run.n}.json").read_text())
        require(out["rc"] == 0, f"{args[:3]} failed in the leader pane: {out['stderr'][-4000:]} {out['stdout'][-6000:]}")
        return json.loads(out["stdout"]) if "--json" in args else out["stdout"]

    return outer, inside


def pick_model(run):
    # More than 10 matches report only a count, so narrow to one family first.
    reply = json.loads(run.call("team-agent", "models", "--provider", "agy", "--search", "helium", "--json", timeout=240))
    require(reply.get("ok"), f"agy catalog: {reply.get('error')} {reply.get('action')}")
    ids = [row["model_id"] for row in reply["models"]]
    require(ids, "agy catalog is empty")
    for preferred in ("gemini-helium-low", "gemini-helium-high"):
        if preferred in ids:
            return preferred
    return ids[0]


def phase_worker(run):
    settings_before = sha256(SETTINGS)
    outer, inside = generic_leader(run)
    model = pick_model(run)
    print("agy model:", model, flush=True)
    before = run.project_entries()
    started = inside("team-agent", "start", "echo", "--provider", "agy", "--model", model, "--bypass", "true",
                     "--role", "Wait for a task. Reply only via send_message to leader.", "--team", "current", "--json")
    require(started["ok"], f"start failed: {started}")
    agent = run.team()["agents"]["echo"]
    worker, pane = agent.get("tmux_socket") or run.team()["tmux_socket"], agent["pane_id"]
    frame = wait(lambda: (f if "team-agent-seat " in (f := run.capture(worker, pane)) and "─" * 40 in f else ""),
                 "agy composer and owned status row", 180)
    require("Do you trust" not in frame and "Agent Not Found" not in frame and "is not recognized" not in frame,
            "startup risk screen")
    argv = run.launch_argv()
    require(argv and all(" --model " + model in a and " --dangerously-skip-permissions" in a for a in argv), f"launch argv: {argv}")
    owned = run.owned_dir()
    require(owned and owned.name.startswith("team-") and owned.parent.name == "agy", f"owned directory: {owned}")
    # agy runs commands in the lexicographically first workspace folder; nested under the project, that is the project.
    require(owned.is_relative_to(run.root), f"owned directory outside the project: {owned}")
    agent_file = owned / ".agents/agents" / f"{owned.name}.md"
    require(agent_file.is_file() and "Wait for a task." in agent_file.read_text(), f"owned agent file: {agent_file}")
    require("run_command" in agent_file.read_text().split("---")[1], "the owned agent cannot run commands")
    configs = sorted(p.relative_to(owned).as_posix() for p in owned.glob("*/*.json"))
    require(len(configs) == 2 and {Path(c).name for c in configs} == {"plugin.json", "mcp_config.json"}, f"owned plugin: {configs}")
    require(run.project_entries() == before, f"project polluted: {run.project_entries()} vs {before}")
    print("owned:", owned, configs, flush=True)

    def round_trip(tag):
        code = f"{tag}-{secrets.token_hex(4).upper()}"
        sent = inside("team-agent", "send", "--detail", "echo", f"Reply to leader via send_message with only {code}.",
                      "--team", "current", "--json")
        require(sent["ok"] and sent.get("live") and sent.get("delivery") == "physical", f"send not physical: {sent}")
        def replied():
            messages = run.observe("inbox", "leader", "-n", "5")["messages"]
            return [m for m in messages if m["sender"] == "echo" and code in m["content"]]
        wait(replied, f"reply {code}", 300)
        print("round trip:", code, flush=True)

    round_trip("A")
    sid = wait(lambda: run.team()["agents"]["echo"].get("session_id"), "session bound from the status row", 120)
    require(UUID.fullmatch(sid), f"not a conversation uuid: {sid}")
    run.conversations.add(sid)
    require(f"session={sid}" in run.capture(worker, pane), "status row does not show the bound conversation")
    health = run.observe("doctor")
    require(health["ok"] and all(link["status"] == "PASS" for link in health["links"]), f"doctor: {health}")
    restarted = inside("team-agent", "restart", "echo", "--team", "current", "--json")
    require(restarted["ok"], f"restart failed: {restarted}")
    agent = run.team()["agents"]["echo"]
    worker, pane = agent.get("tmux_socket") or run.team()["tmux_socket"], agent["pane_id"]
    wait(lambda: f"session={sid}" in run.capture(worker, pane) or run.team()["agents"]["echo"].get("session_id") == sid,
         "resumed onto the same conversation", 180)
    round_trip("B")
    require(run.team()["agents"]["echo"].get("session_id") == sid, "restart changed the conversation")
    stopped = inside("team-agent", "stop", "--team", "current", "--json")
    require(stopped["ok"], f"stop failed: {stopped}")
    wait(lambda: not agent_file.exists() and not any(owned.glob("*/*.json")), "owned agy files removed", 60)
    require(run.project_entries() == before, "project polluted after stop")
    require(sha256(SETTINGS) == settings_before, "user agy settings changed")
    print("PHASE W PASS", flush=True)


def phase_leader(run, pi_model):
    settings_before = sha256(SETTINGS)
    model = pick_model(run)
    require("--external-leader" in run.call("team-agent", "agy", "--help"), "agy launcher help")
    # Nested under the workspace so that agy runs the leader's commands in the workspace.
    carriers = run.root / ".team/runtime/leader-agents"
    carriers_before = set(carriers.iterdir()) if carriers.exists() else set()
    marker = f"M34LIVE{secrets.token_hex(3).upper()}"
    listed_before = conversation_ids()
    driver = "import pty,sys; pty.spawn([sys.executable,'-c',*sys.argv[1:]])"
    start = "import os,sys,termios;termios.tcsetwinsize(0,(50,220));os.execvp(sys.argv[1],sys.argv[1:])"
    client = subprocess.Popen([sys.executable, "-I", "-c", driver, start, "team-agent", "agy", "--",
                               "--model", model, "--dangerously-skip-permissions"],
                              env=run.env, cwd=run.root, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL)
    try:
        receiver = wait(lambda: run.team().get("leader_receiver"), "agy leader binding", 120)
        require(receiver["provider"] == "agy" and receiver.get("provider_attribution") == "attributed",
                f"leader not attributed to agy: {receiver}")
        leader, lpane = receiver["tmux_socket"], receiver["pane_id"]
        session = run.call(*run.tmux(leader), "display-message", "-p", "-t", lpane, "#{session_name}")
        require(session.startswith("team-agent-leader-agy-"), f"leader session name: {session}")
        new = (set(carriers.iterdir()) if carriers.exists() else set()) - carriers_before
        require(len(new) == 1, f"one private leader agent directory expected: {new}")
        carrier_dir = new.pop()
        carrier = carrier_dir / ".agents/agents/team-agent-leader.md"
        require(carrier.is_file() and "Operate teams only through" in carrier.read_text(), f"leader carrier: {carrier}")
        require("run_command" in carrier.read_text().split("---")[1], "the leader agent cannot run team-agent commands")
        require(any(" --agent team-agent-leader" in a and str(carrier_dir) in a
                    for a in subprocess.run(["ps", "-A", "-ww", "-o", "args="], capture_output=True, text=True).stdout.splitlines()),
                "leader launch argv does not name its private agent")
        wait(lambda: "─" * 40 in run.capture(leader, lpane) and "Do you trust" not in run.capture(leader, lpane),
             "agy leader composer", 180)
        rows = json.loads(run.call("team-agent", "leaders", "--json"))
        rows = rows.get("leaders", rows) if isinstance(rows, dict) else rows
        mine = [r for r in rows if str(r.get("workspace", "")) == str(run.root)]
        require(mine and mine[0]["provider"] == "agy" and mine[0]["provider_attribution"] == "attributed", f"leaders: {mine}")
        code = secrets.token_hex(4).upper()

        def ask(text):
            run.call(*run.tmux(leader), "set-buffer", "-b", "task", text)
            run.call(*run.tmux(leader), "paste-buffer", "-p", "-d", "-b", "task", "-t", lpane)
            time.sleep(0.3)
            run.call(*run.tmux(leader), "send-keys", "-t", lpane, "Enter")

        ask(f"{marker}: run exactly these two shell commands, once each, then answer DONE.\n"
            f"team-agent start helper --provider pi --model {pi_model} --bypass true --role 'Reply only via send_message to leader.'\n"
            f"team-agent send helper 'Reply to leader via send_message with only {code}.'")
        native_retries = 0

        def replied():
            frame = run.capture(leader, lpane)
            if re.search(r"Team Agent message from helper:.*?" + code, frame, re.S):
                return True
            # A native backend refusal ends the turn before any tool runs; the operator re-asks.
            turn = frame.rsplit(marker, 1)[-1]
            nonlocal native_retries
            if "Eligibility check failed" in turn and native_retries < 3:
                native_retries += 1
                print("native eligibility error; re-asking", native_retries, flush=True)
                time.sleep(20)
                ask(f"{marker} retry {native_retries}: run those two team-agent shell commands exactly once each "
                    "(skip any that already succeeded), then answer DONE.")
                time.sleep(10)
            return False

        wait(replied, "Pi teammate reply delivered into the agy leader pane", 900)
        require("helper" in run.team().get("agents", {}), "the helper was not started in the workspace team")
        replies = run.observe("inbox", "leader", "-n", "5")["messages"]
        require(any(m["sender"] == "helper" and code in m["content"] for m in replies), "reply not in the leader inbox")
        print("leader received the Pi reply:", code, flush=True)
        ask("Run exactly once: team-agent stop --json. Then answer STOPPED.")
        wait(lambda: run.team().get("agents", {}).get("helper", {}).get("runtime_status") not in ("running", None)
             or "STOPPED" in run.capture(leader, lpane).rsplit("Run exactly once", 1)[-1], "team stop by the agy leader", 300)
        run.call(*run.tmux(leader), "send-keys", "-t", lpane, "-l", "/exit")
        time.sleep(0.3)
        run.call(*run.tmux(leader), "send-keys", "-t", lpane, "Enter")
        rc = wait(lambda: client.poll() is not None and (client.returncode,), "launcher exit", 120)[0]
        require(rc == 0, f"launcher exited {rc}")
        wait(lambda: not carrier_dir.exists(), "private leader agent directory removed", 30)
        rows = json.loads(run.call("team-agent", "leaders", "--json"))
        rows = rows.get("leaders", rows) if isinstance(rows, dict) else rows
        require(not [r for r in rows if str(r.get("workspace", "")) == str(run.root) and r.get("status") == "LIVE"],
                "leader still listed LIVE after exit")
        require(sha256(SETTINGS) == settings_before, "user agy settings changed")
        print("PHASE L PASS", flush=True)
    finally:
        if client.poll() is None:
            client.terminate()
            client.wait(timeout=10)
        fresh = conversation_ids(titles=True)
        run.conversations.update(i for i, title in fresh.items() if i not in listed_before and marker in title)
        others = [i for i in fresh if i not in listed_before and i not in run.conversations]
        if others:
            print("new conversations not attributable to this run (left alone):", others, flush=True)


def conversation_ids(titles=False):
    out = subprocess.run(["agy", "conversations", "list", "--limit", "0"], capture_output=True, text=True, timeout=180).stdout
    rows = {}
    for line in out.splitlines():
        m = UUID.match(line)
        if m:
            rows[m.group(0)] = line.split(None, 6)[-1] if len(line.split()) > 6 else ""
    return rows if titles else set(rows)


def test_agy_live(phase=None, pi_model="openai-codex/gpt-6.3-astra", min_free=2):
    if phase is None:
        from unittest import SkipTest
        raise SkipTest("requires --live and a phase")
    leases, free = pool_free()
    print(f"cockpit agy pool: {leases} leases, {free} free of {POOL_CAPACITY}", flush=True)
    if free < min_free:
        print(f"BLOCKED: Cockpit agy pool has {leases} leases ({free} free); need {min_free} free", flush=True)
        sys.exit(3)
    print(subprocess.run(["team-agent", "--version"], capture_output=True, text=True).stdout.strip(), flush=True)
    for name in (["worker", "leader"] if phase == "all" else [phase]):
        run = Run(name)
        try:
            phase_worker(run) if name == "worker" else phase_leader(run, pi_model)
        except BaseException:
            # Keep this run's own state and logs (never the user's) for diagnosis.
            keep = LIVE_ROOT / "failed" / run.root.name
            shutil.copytree(run.root / ".team", keep / ".team", ignore_dangling_symlinks=True,
                            ignore=shutil.ignore_patterns("*.sock", "tmux-*"), dirs_exist_ok=True)
            print("kept failure state:", keep, flush=True)
            raise
        finally:
            run.cleanup()
            shutil.rmtree(run.root, ignore_errors=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", action="store_true", required=True)
    parser.add_argument("--phase", choices=["worker", "leader", "all"], required=True)
    parser.add_argument("--pi-model", default="openai-codex/gpt-6.3-astra")
    parser.add_argument("--min-free", type=int, default=2,
                        help="free pool slots required; 1 runs one phase at a time on a single slot (leader-approved)")
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("requires macOS")
    test_agy_live(args.phase, args.pi_model, args.min_free)
    print("PASS")
