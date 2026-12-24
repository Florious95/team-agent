"""A team on another computer over SSH (M53), against a real loopback OpenSSH server.

run.py starts a throwaway sshd for the case. This driver is the local computer: home `h`, workspace `w`.
The other computer has its own home, workspace and tmux directory under `far`. Its login shell alone puts
the candidate on PATH and prints a banner; the account's environment carries a foreign seat's identity.
Teammates are the product's own fake provider: a task line `TEAM_AGENT_MESSAGE {...}` makes it report one result.

Both ends share one machine, account and binary, so a pass does not prove a cross-machine network,
version skew, a real login environment, provider login or keychain access.
"""
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import signal
import subprocess
import sys
import time

from core import require

NATIVE = None
DIRS = ("far", "op")
FAKE = ("--provider", "fake", "--model", "fake", "--bypass", "false")
LOGIN = """\
# Runs inside the sandbox for every SSH command, like the account's shell on the other computer.
if [ -e ssh/bare.on ]; then HOME=@/far/bare; else HOME=@/far/h; fi
USER=fixture SHELL=/bin/sh LANG=en_US.UTF-8 PATH=/usr/bin:/bin TMPDIR=@/far/t TMUX_TMPDIR=@/far/t
export HOME USER SHELL LANG PATH TMPDIR TMUX_TMPDIR
export TMUX=/nowhere/default,1,0 TMUX_PANE=%77 TEAM_AGENT_AGENT_ID=stranger TEAM_AGENT_TEAM_ID=elsewhere
if [ ! -e ssh/cut.on ]; then cd "$HOME" && exec /bin/sh -c "$ASKED"; fi
# Withhold the closing control line until the driver has killed the client.
(cd "$HOME" && exec /bin/sh -c "$ASKED") | while IFS= read -r line; do
  case "$line" in
    "team-agent-node end "*) : > ssh/cut.reached; n=0
      while [ ! -e ssh/cut.release ] && [ $n -lt 600 ]; do sleep 0.05; n=$((n + 1)); done; exit;;
  esac
  printf '%s\\n' "$line"
done
"""
PROFILE = """\
echo 'Welcome to the other computer'
export PATH=@/bin:/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin
"""


def operate(folder):
    """Runs in an operator's pane, which leads a team: one public command at a time."""
    n = 0
    while True:
        n += 1
        ask = Path(folder) / f"{n}.ask"
        while not ask.exists():
            time.sleep(0.02)
        proc = subprocess.run(["team-agent", *json.loads(ask.read_text())], stdin=subprocess.DEVNULL,
                              capture_output=True, text=True)
        temp = ask.with_suffix(".tmp")
        temp.write_text(json.dumps([proc.returncode, proc.stdout, proc.stderr]))
        temp.rename(ask.with_suffix(".done"))


class Out:
    def __init__(self, args, code, out, err):
        self.args, self.code, self.out, self.err = list(args), code, out, err

    @property
    def data(self):
        try:
            return json.loads(self.out)
        except ValueError:
            raise RuntimeError(f"no JSON receipt: {self}")

    def ok(self):
        require(self.code == 0 and self.data.get("ok") is not False, f"refused: {self}")
        return self.data

    def refused(self, reason, code=1):
        require(self.code == code and reason in self.out, f"not refused as {reason}: {self}")
        return self.data

    def __str__(self):
        return f"{' '.join(self.args)[:200]} -> {self.code} {self.out[-900:]} {self.err[-300:]}"


class Computer:
    """One home, one workspace and one tmux directory."""

    def __init__(self, c, home, work, tmp, env):
        self.c, self.home, self.work, self.tmp = c, home, work, tmp
        self.env = {**env, "HOME": str(home), "TMPDIR": str(tmp), "TMUX_TMPDIR": str(tmp)}
        self.asked, self.pane_socket = 0, None

    def run(self, *args, stdin=None, timeout=90):
        p = subprocess.run(["team-agent", *args], env=self.env, cwd=self.work, input=stdin,
                           stdin=subprocess.DEVNULL if stdin is None else None, capture_output=True, timeout=timeout)
        return Out(args, p.returncode, p.stdout.decode(), p.stderr.decode())

    def lead(self, name):
        """Open an operator pane here. Commands given to `pane` run inside it."""
        self.folder = self.c.root / "op" / name
        self.folder.mkdir()
        self.pane_socket = self.folder / "tmux"
        subprocess.run(["tmux", "-f", "/dev/null", "-S", str(self.pane_socket), "new-session", "-d", "-x", "154", "-y", "42",
                        "-s", "op", sys.executable, "-BsES", str(self.c.root / "code/ssh_node.py"), str(self.folder)],
                       env=self.env, cwd=self.work, check=True, stdin=subprocess.DEVNULL, timeout=10)

    def pane(self, *args):
        self.asked += 1
        ask = self.folder / f"{self.asked}.ask"
        temp = ask.with_suffix(".new")
        temp.write_text(json.dumps(args))
        temp.rename(ask)
        done = ask.with_suffix(".done")
        self.c.wait(done.exists, f"{args[0]} did not return in the operator pane", 90)
        return Out(args, *json.loads(done.read_text()))

    def sockets(self):
        return [p for p in self.tmp.glob("tmux-*/*") if p.is_socket()]

    def seats(self):
        """Live teammate panes: (tmux session, window name) -> process."""
        found = {}
        for path in self.sockets():
            rows = self.c.tmux("list-panes", "-a", "-F", "#{session_name}\t#{window_name}\t#{pane_pid}\t#{pane_dead}",
                               endpoint=path, check=False)
            for row in rows.splitlines():
                session, window, pid, dead = row.split("\t")
                if dead == "0":
                    found[session, window] = int(pid)
        return found

    def seat(self, name, team="current"):
        session = self.state()["teams"][team]["session_name"]
        return self.seats().get((session, name))

    def state(self):
        return json.loads((self.work / ".team/runtime/state.json").read_text())

    def inbox(self, name, team="current"):
        return self.run("inbox", name, "-n", "50", "--team", team, "--json").ok()["messages"]

    def snapshot(self):
        """Everything this computer owns: every file, and every live teammate."""
        files = {}
        for base in (self.home, self.work):
            for path in sorted(base.rglob("*")):
                if path.is_file() and path.parent / path.stem != self.home / ".team-agent/nodes":  # the registry and its lock
                    files[str(path)] = hashlib.sha256(path.read_bytes()).hexdigest()
        return files, self.seats()

    def close(self):
        for path in [*self.sockets(), *([self.pane_socket] if self.pane_socket else [])]:
            if path.is_socket():
                self.c.tmux("kill-server", endpoint=path, check=False)


class World:
    def __init__(self, c):
        self.c = c
        root, far = c.root, c.root / "far"
        for name in ("h", "bare", "w", "t"):
            (far / name).mkdir()
        self.ssh = root / "ssh"
        (self.ssh / "login").write_text(LOGIN.replace("@", str(root)))
        (far / "h/.profile").write_text(PROFILE.replace("@", str(root)))
        (far / "bare/.profile").write_text("export PATH=/usr/bin:/bin\n")
        wrapper = root / "bin/ssh"  # the only seam: the system client with this case's config
        wrapper.write_text(f"""#!/bin/sh
printf '%s\\0' "$@" > {self.ssh}/argv.$$
echo $$ > {self.ssh}/client.pid
exec /usr/bin/ssh -F {self.ssh}/client.conf "$@"
""")
        wrapper.chmod(0o555)
        self.here = Computer(c, root / "h", c.work, root / "t", c.env)
        self.far = Computer(c, far / "h", far / "w", far / "t", {**c.env, "USER": "fixture"})
        self.words = []  # text that must never appear among ssh's arguments
        self.before = None

    def calls(self):
        """Arguments of every SSH connection so far."""
        return [p.read_text().split("\0")[:-1] for p in self.ssh.glob("argv.*")]

    def raw(self, host, command, text=""):
        p = subprocess.run(["ssh", "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--", host, command],
                           env=self.here.env, input=text, capture_output=True, text=True, timeout=30)
        return Out([host, command], p.returncode, p.stdout, p.stderr)

    def twin(self):
        """A local team with the same team and seat names as the remote one. It must never change."""
        self.here.lead("here")
        self.here.pane("start", "worker", *FAKE, "--role", "LOCAL", "--json").ok()
        require(self.here.seat("worker"), "fixture: no local worker pane")
        self.before = self.settled(self.here)

    def settled(self, computer):
        last = None
        for _ in range(14):
            now = computer.snapshot()
            if now == last:
                return now
            last = now
            time.sleep(1.5)
        raise RuntimeError("fixture: the computer never became quiet")

    def untouched(self, step):
        files, seats = self.here.snapshot()
        changed = sorted(k for k in {*files, *self.before[0]} if files.get(k) != self.before[0].get(k))
        require(not changed and seats == self.before[1], f"{step} changed this computer: {changed[:5]}")
        for call in self.calls():
            require(not any(word in arg for word in self.words for arg in call), f"{step} put user text in ssh's arguments")

    def node(self, *args, stdin=None):
        """Run one command with --json, on this computer, and check that only the other one was used."""
        out = self.here.run(*args, "--json", stdin=stdin)
        self.untouched(" ".join(args[:2]))
        return out

    def on(self, *args, name="mini", stdin=None):
        out = self.node(*args, "--node", name, stdin=stdin)
        first = list(out.data)[:2]
        require(first == ["node", "node_note"] and out.data["node"] == name
                and out.data["node_note"] == f"Add --node {name} to follow-up commands.", f"no node fields first: {out}")
        return out

    def add(self, name="mini", target="mini-ssh"):
        return self.node("node", "add", name, target, "--workspace", str(self.far.work))

    def close(self):
        (self.ssh / "cut.release").touch()
        self.far.close()
        self.here.close()
        # The agenda locks of the other computer's teams are named after their directories. Remove only those.
        for path in (self.far.work / ".team" / kind / team for kind in ("agenda", "submit-followups") for team in ("current", "ops")):
            name = f"team-agent.agenda.{hashlib.sha256(str(path).encode()).hexdigest()}.lock"
            Path(f"/private/tmp/ta-agenda-{os.getuid()}", name).unlink(missing_ok=True)


def values(data, key):
    """Every value stored under `key`, at any depth."""
    for k, v in data.items() if isinstance(data, dict) else enumerate(data) if isinstance(data, list) else ():
        if k == key:
            yield v
        yield from values(v, key)


def job(token, name):
    return 'TEAM_AGENT_MESSAGE {"message_id":"%s%s"}' % (name, token)


def reported(message):
    """The teammate's report_result envelope arrived, not just a line of text."""
    return message["kind"] == "result" and message["envelope"]["status"] == "success"


def lifecycle(w, do):
    """Start from a role file, add, clone, stop, start and restart, through `do`. All effects must be on `far`."""
    far, token = w.far, w.c.token
    role = w.c.root / "op/worker-role.md"
    role.write_text(f"---\nname: worker\nrole: Remote worker\nprovider: fake\nmodel: fake\n---\nROLE{token}\n")
    w.words += [token, str(role)]
    started = do("start", "worker", "--role-file", str(role), "--bypass", "false").ok()
    worker = far.seat("worker")
    require(worker, "no worker pane")
    require(f"ROLE{token}" in (far.work / ".team/start-source/current/agents/worker.md").read_text(), "the role file did not arrive")
    do("agent", "add", "second", *FAKE, "--role", "SECOND").ok()
    do("agent", "clone", "worker", "--as", "twin").ok()
    second = far.seat("second")
    require(second and far.seat("twin"), "added or cloned teammate is not running")
    do("stop", "second").ok()
    require(not far.seat("second"), "stopped teammate still runs")
    do("start", "second").ok()
    do("agent", "restart", "second").ok()
    require(far.seat("second") not in (None, second), "restarted teammate is not a new process")
    require(names(do("status")) == {"worker", "second", "twin"}, "status roster")
    links = do("doctor").ok()["links"]
    require([link["status"] for link in links] == ["PASS"] * 6, f"doctor: {links}")
    require(far.seat("worker") == worker, "the first teammate was replaced")
    return started, worker


def names(out):
    require(out.code == 0, f"status refused: {out}")
    return {node["name"] for node in out.data["nodes"]}


def control(w):
    """No M53 feature: the server, both homes, the fake teammate and the cut must work on any build."""
    c, token = w.c, w.c.token
    out = w.raw("mini-ssh", "exec \"$SHELL\" -lc 'command -v team-agent; echo $HOME $TMUX_PANE; team-agent --version'")
    banner, binary, place, version = out.out.splitlines()
    require(out.code == 0 and banner.startswith("Welcome") and binary == str(c.root / "bin/team-agent")
            and place == f"{w.far.home} %77" and version == c.report["candidate"], f"login environment: {out}")
    require(w.raw("dead-ssh", "true").code == 255 and w.raw("stranger-ssh", "true").code == 255, "a bad host accepted a login")
    (w.ssh / "bare.on").touch()
    require(w.raw("mini-ssh", "exec \"$SHELL\" -lc 'exec team-agent __node-exec x'").code == 127, "the bare login found team-agent")
    (w.ssh / "bare.on").unlink()
    # An ordinary pane-led team on the other computer, and a line-for-line view of its stored text.
    w.far.lead("far")
    pane = lambda *args: w.far.pane(*args, "--json")
    _, pid = lifecycle(w, pane)
    cursor = pane("inbox", "leader", "--after", "end").ok()["cursor"]
    text = f"first {token}\n{job(token, 'control')}\n"
    pane("send", "worker", text).ok()
    reply, = pane("inbox", "leader", "--after", cursor, "--wait", "20").ok()["messages"]
    require(reply["sender"] == "worker" and f"control{token}" in reply["content"] and reported(reply), f"the fake teammate's report: {reply}")
    require([m["content"] for m in w.far.inbox("worker")] == [text], "stored text differs")
    # The cut: a lost client yields 255, and work already started on the other side goes on.
    (w.ssh / "cut.on").touch()
    p = subprocess.Popen(["ssh", "-T", "--", "mini-ssh", "echo begin; touch ran; echo team-agent-node end x 0"], env=w.here.env,
                         stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    cut(w)
    require(p.communicate(timeout=10)[0] == b"begin\n" and p.returncode != 0 and (w.far.home / "ran").exists(),
            "the cut did not lose only the closing line")
    require(w.far.seat("worker") == pid, "a teammate died with an SSH connection")
    w.settled(w.far)
    pane("team", "restart", "--allow-fresh").ok()
    pane("team", "stop").ok()
    require(not w.far.seats(), "a stopped teammate is still running")


def cut(w):
    """Kill the SSH client after the other side has finished, before its closing line gets out."""
    w.c.wait((w.ssh / "cut.reached").exists, "the remote command did not finish", 60)
    os.kill(int((w.ssh / "client.pid").read_text()), signal.SIGKILL)
    (w.ssh / "cut.on").unlink()


def heal(w):
    (w.ssh / "cut.release").touch()
    time.sleep(0.3)
    for name in ("cut.release", "cut.reached"):
        (w.ssh / name).unlink()


def journey(w):
    c, far, token = w.c, w.far, w.c.token
    w.twin()
    store = w.here.home / ".team-agent/nodes.json"
    added = w.add().ok()
    require(added["status"] == "added" and added["version"] and added["workspace"] == str(far.work), f"add receipt: {added}")
    require(store.stat().st_mode & 0o777 == 0o600 and json.loads(store.read_text()) == {
        "schema_version": 1, "nodes": {"mini": {"ssh_target": "mini-ssh", "workspace": str(far.work)}}}, "node store")
    saved = store.read_bytes()
    require(w.add().ok()["status"] == "unchanged" and store.read_bytes() == saved, "same node added twice")
    w.add(target="dead-ssh").refused("node_exists")
    require(store.read_bytes() == saved, "a refused add changed the store")
    row, = w.node("node", "list").ok()["nodes"]
    require(row == {"name": "mini", "ssh_target": "mini-ssh", "workspace": str(far.work)}, f"list row: {row}")

    # Start from a role file that exists only here; then every lifecycle verb lands on the other computer.
    started, worker = lifecycle(w, w.on)
    require(started.get("reply_command"), f"no reply command: {started}")
    team = far.state()["teams"]["current"]
    for record in (team["team_owner"], team["leader_receiver"]):
        require(record["kind"] == "node" and not {"host", "pane_id", "tmux_socket"} & set(record), f"leader record: {record}")
    for path in [p for key in ("role_file", "dynamic_role_file") for data in (started, far.state()) for p in values(data, key)]:
        require(not path or (far.work in Path(path).parents and Path(path).exists()), f"temporary role path kept: {path}")

    # Exact bytes, nothing executed, signed by the leader; the reply is collected as the receipt says.
    body = (f"He said \"now\" and 'later' {token}\n$(touch {c.root}/pwned) `touch {c.root}/pwned`\n"
            f"你好，节点 — done\n{job(token, 'job')}\n")
    sent = w.on("send", "worker", "--stdin", stdin=body.encode()).ok()
    message, = [m for m in far.inbox("worker") if token in m["content"]]
    require(message["content"] == body and message["sender"] == "leader", f"stored message: {message}")
    argv = shlex.split(sent["reply_command"])
    require(argv[:3] == ["team-agent", "inbox", "leader"] and argv[argv.index("--node") + 1] == "mini"
            and "--after" in argv and "--wait" in argv and argv[-1] == "--json", f"reply command: {argv}")
    replies = w.node(*argv[1:-1]).ok()
    reply, = replies["messages"]
    require(reply["sender"] == "worker" and f"job{token}" in reply["content"] and reported(reply) and replies["cursor"], f"reply: {replies}")
    require(not (c.root / "pwned").exists(), "message text was executed")
    c.wait(lambda: far.seat("worker") == worker, "the worker did not outlive the connections", 1)
    require(w.on("send", "leader", "note " + token).ok()["status"] == "stored", "mail to a mailbox leader")

    # A whole-team restart keeps the mailbox leader, then the team and the node go away.
    w.on("team", "restart", "--allow-fresh").ok()
    require(far.state()["teams"]["current"]["team_owner"]["kind"] == "node" and far.seat("worker"), "restart lost the team")
    w.on("team", "stop").ok()
    require(not far.seats(), "a teammate outlived the team stop")
    require(w.node("node", "remove", "mini").ok()["status"] == "removed" and not w.node("node", "list").ok()["nodes"],
            "node still registered")
    w.on("status").refused("node_not_found")


def refusals(w):
    """Definite failures: nothing done there, nothing changed here, and never a local fallback."""
    far, store = w.far, w.here.home / ".team-agent/nodes.json"
    w.twin()
    before = far.snapshot()
    w.on("stop", "worker", name="ghost").refused("node_not_found")
    require(not w.calls(), "an unknown node opened a connection")
    for name, target, reason in (("down", "dead-ssh", "node_unreachable"), ("new", "stranger-ssh", "node_unreachable")):
        w.add(name, target).refused(reason)
        require(not store.exists() or name not in store.read_text(), f"{name} was registered")
    require((w.ssh / "nobody").read_text() == "", "an unknown host key was trusted")
    (w.ssh / "bare.on").touch()
    w.add("bare").refused("node_team_agent_missing")
    (w.ssh / "bare.on").unlink()
    # A node that dies after it was registered: same-named local teammates must survive every verb.
    w.add().ok()
    conf = w.ssh / "client.conf"
    good = conf.read_text()
    mini, _, dead = re.findall(r"^Port \d+$", good, re.M)
    conf.write_text(good.replace(mini, dead, 1))
    for args in (("stop", "worker"), ("team", "stop"), ("agent", "restart", "worker"), ("send", "worker", "hello"),
                 ("start", "worker", *FAKE), ("agent", "clone", "worker", "--as", "twin"), ("status",)):
        w.on(*args).refused("node_unreachable")
    conf.write_text(good)
    # Wrong use is refused before any connection.
    count = len(w.calls())
    for args in (("status", "--workspace", "relative/dir"), ("route",), ("start", "x", "--from", "./team")):
        w.node(*args, "--node", "mini").refused("", 2)
    require(len(w.calls()) == count, "a usage error opened a connection")
    # The entry on the other computer refuses a request that names a further node. The same request without it runs.
    count, token = len(w.calls()), "0" * 32
    for code, extra in ((0, []), (2, ["--node=mini"])):
        ask = json.dumps({"node": "mini", "argv": ["leaders", "--json", *extra], "content_len": 0}) + "\n"
        out = w.raw("mini-ssh", f"exec \"$SHELL\" -lc 'exec team-agent __node-exec {token}'", ask)
        require(out.code == code and out.out.endswith(f"\nteam-agent-node end {token} {code}\n"), f"chained node: {out}")
    require(len(w.calls()) == count + 2, "a chained node was contacted")
    require(far.snapshot() == before, "a refused command changed the other computer")


def disconnect(w):
    """The connection dies after the work was done: say so, never repeat it, and let the caller retry a send."""
    far, token = w.far, w.c.token
    w.twin()
    w.add().ok()
    w.on("start", "worker", *FAKE, "--role", "REMOTE").ok()
    worker = far.seat("worker")
    require(worker, "no remote worker pane")

    def lose(*args):
        (w.ssh / "cut.on").touch()
        count = len(w.calls())
        p = subprocess.Popen(["team-agent", *args, "--node", "mini", "--json"], env=w.here.env, cwd=w.here.work,
                             stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        cut(w)
        streams = p.communicate(timeout=30)
        data = Out(args, p.returncode, *streams).refused("node_outcome_unknown")
        time.sleep(1)
        require(len(w.calls()) == count + 1, "an unknown outcome was retried")
        heal(w)
        w.untouched("lost " + args[0])
        require(far.seat("worker") == worker, "a teammate died with the connection")
        return data

    text = "once " + token
    lost = lose("send", "worker", text)
    require(lost["message_id"], f"no message id to retry with: {lost}")
    again = w.on("send", "worker", text, "--message-id", lost["message_id"]).ok()
    require(again["message_id"] == lost["message_id"], "the retry is another message")
    require([m["content"] for m in far.inbox("worker")].count(text) == 1, "one message was not stored exactly once")
    lost = lose("agent", "add", "late", *FAKE, "--role", "LATE")
    require("status" in lost["action"] and "--node mini" in lost["action"], f"no way to check: {lost}")
    require(far.seat("late"), "work the other side had accepted was undone")
    require(names(w.on("status")) == {"worker", "late"}, "status after reconnecting")
    w.on("team", "stop").ok()
    require(not far.seats(), "a teammate outlived the team stop")


def pane_led(w):
    """A team led from a pane on the other computer: talk to it, but take it over only on purpose."""
    far, token, ops = w.far, w.c.token, ("--team", "ops")
    w.twin()
    w.add().ok()
    far.lead("far")
    far.pane("start", "worker", *FAKE, "--role", "THEIRS", "--team", "ops", "--json").ok()
    worker, epoch = far.seat("worker", "ops"), far.state()["teams"]["ops"]["team_owner"]
    require(worker, "no pane-led worker")
    require(names(w.on("status", *ops)) == {"worker"}, "status of a pane-led team")
    w.on("send", "worker", "hello " + token, *ops).ok()
    message, = [m for m in far.inbox("worker", "ops") if token in m["content"]]
    require(message["sender"] == "operator", f"sender: {message}")
    for args in (("stop", "worker"), ("team", "stop"), ("agent", "restart", "worker"), ("agent", "clone", "worker", "--as", "twin"),
                 ("agent", "add", "extra", *FAKE)):
        action = w.on(*args, *ops).refused("team_owner_mismatch")
        require(far.seats() == {k: v for k, v in far.seats().items() if v == worker}, f"{args} had an effect")
    require(far.state()["teams"]["ops"]["team_owner"] == epoch, "a refusal changed the owner")
    w.on("claim-leader", *ops).refused("force_confirm_required")
    hint, = {a for a in values(action, "action") if isinstance(a, str) and a.startswith("team-agent claim-leader")}
    argv = shlex.split(hint)
    require({"--node", "--workspace", "--team", "--confirm"} <= set(argv), f"takeover hint: {hint}")
    w.node(*[a for a in argv[1:] if a != "--json"]).ok()
    require(far.state()["teams"]["ops"]["team_owner"]["kind"] == "node" and far.seat("worker", "ops") == worker,
            "takeover did not move only the leader")
    far.pane("stop", "worker", *ops, "--json").refused("team_owner_mismatch")
    require(far.seat("worker", "ops") == worker, "the former leader still stops the team")
    w.on("stop", "worker", *ops).ok()
    require(not far.seat("worker", "ops"), "stopped teammate still runs")
    w.on("start", "worker", *ops).ok()
    # The other computer's operator can take it back, also only on purpose.
    far.pane("claim-leader", *ops, "--json").refused("force_confirm_required")
    far.pane("claim-leader", *ops, "--confirm", "--json").ok()
    w.on("team", "stop", *ops).refused("team_owner_mismatch")
    far.pane("team", "stop", *ops, "--json").ok()


def run(c):
    w = World(c)
    try:
        {"control": control, "journey": journey, "refusals": refusals, "disconnect": disconnect, "pane-led": pane_led}[c.scenario](w)
        c.report["connections"] = len(w.calls())
        if w.before:
            w.untouched("the case")
            c.report["local_untouched"] = True
            w.here.pane("team", "stop", "--json").ok()
    finally:
        w.close()


if __name__ == "__main__":
    operate(sys.argv[1])
