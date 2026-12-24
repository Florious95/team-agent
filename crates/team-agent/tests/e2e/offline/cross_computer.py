"""Real acceptance: a Pi leader on this MacBook, a Pi worker on the Mac mini, one SSH link between them (M54, segment A).

    python3 -IB cross_computer.py --bin CANDIDATE --old BASELINE [--host macmini] [--case NAME ...]

Not a lane, and never part of the regular regression. The cases are those of node_return.py. Its driver runs here in
the usual sandbox with its own mock model. On the other computer the same suite runs scenario `far-end` in the same
sandbox: a throwaway loopback sshd, an isolated workspace, a real Pi and that computer's own mock model.

Only this script uses the account's existing login: to stage files, to relay the driver's questions, and to hold a
test-only local tunnel to the throwaway sshd. The product sees just the tunnel's port and a throwaway key whose private
half never leaves this computer. Dropping the tunnel is the outage. Model traffic never crosses the link.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run as suite

LOGIN = ["/usr/bin/ssh", "-T", "-a", "-x", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "ControlPath=none",
         "-o", "UpdateHostKeys=no", "-o", "StrictHostKeyChecking=yes"]


def say(value):
    print(json.dumps(value), flush=True)


# --- on the other computer ---

def far(args):
    """Run the far end and answer one JSON line per question. The end of standard input ends everything."""
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
    client = sys.stdin.readline()
    report, rows = {}, SimpleNamespace(bin=args.bin, old=args.old, tools=None, prefix=[], timeout=args.timeout,
                                       scratch=args.scratch, peer=lambda root: suite.Sshd(root, client))
    worker = threading.Thread(target=lambda: report.update(suite.run("node_return", "far-end", rows)))
    worker.start()
    root = None
    while worker.is_alive() and not (root and (root / "rpc/ready").exists()):
        root = next(Path(args.scratch).glob("m35-*"), None)
        time.sleep(0.05)
    if worker.is_alive():
        port = next(line.split()[1] for line in (root / "ssh/sshd.conf").read_text().splitlines() if line.startswith("Port "))
        say({"port": int(port), "host": (root / "ssh/host.pub").read_text()})
    n = 0
    for line in sys.stdin:
        n += 1
        answer = ask(root / "rpc", n, line, worker.is_alive)
        say(answer)
    if worker.is_alive():
        ask(root / "rpc", n + 1, '["quit", []]', lambda: False)
    worker.join()
    say(report)


def ask(folder, n, line, alive):
    temp = folder / f"{n}.new"
    temp.write_text(line)
    temp.rename(folder / f"{n}.ask")
    done = folder / f"{n}.done"
    while not done.exists():
        if not alive():
            return [False, "the far end has stopped"]
        time.sleep(0.01)
    return json.loads(done.read_text())


# --- on this computer ---

class Link:
    """Takes the place of `Sshd` in run.py: the way to the other computer, and the relay to its far end."""

    def __init__(self, root, options):
        self.root, self.options, self.tunnel, self.report = root, options, None, {}
        self.folder = root / "ssh"
        self.folder.mkdir(mode=0o700)
        (self.folder / "relayed").touch()
        subprocess.run(["/usr/bin/ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "fixture", "-f", str(self.folder / "client")],
                       env={}, stdin=subprocess.DEVNULL, check=True, timeout=10)
        stage = options.stage
        self.scratch = remote(options.host, f"mktemp -d {stage}/s.XXXXXX").strip()
        command = shlex.join(["/usr/bin/python3", "-IB", f"{stage}/tests/e2e/offline/cross_computer.py", "--far", "--scratch", self.scratch,
                              "--bin", f"{stage}/bin", "--old", f"{stage}/old", "--timeout", str(options.timeout + 60)])
        self.relay = subprocess.Popen([*LOGIN, options.host, command], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                                      start_new_session=True)
        self.lock = threading.Lock()
        first = self.exchange((self.folder / "client.pub").read_text())
        if "port" not in first:
            raise RuntimeError(f"fixture: the far end did not start: {first}")
        self.far_port = first["port"]
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            self.port = probe.getsockname()[1]
        if 9900 in (self.port, self.far_port):
            raise RuntimeError("fixture: refusing port 9900")
        (self.folder / "known").write_text(f"[127.0.0.1]:{self.port} {first['host']}")
        self.params = dict(SSHD=f"localhost:{self.port}", DEAD=f"localhost:{self.port}")
        self.user = remote(options.host, "id -un").strip()

    def exchange(self, line):
        self.relay.stdin.write(line.rstrip("\n") + "\n")
        self.relay.stdin.flush()
        return json.loads(self.relay.stdout.readline() or '[false, "the relay ended"]')

    def start(self, params, profile):
        (self.folder / "client.conf").write_text(f"""Host mini-ssh
HostName 127.0.0.1
Port {self.port}
User {self.user}
IdentityFile {self.folder}/client
IdentitiesOnly yes
IdentityAgent none
UserKnownHostsFile {self.folder}/known
GlobalKnownHostsFile /dev/null
StrictHostKeyChecking yes
""")
        self.link_up()
        threading.Thread(target=self.serve, daemon=True).start()

    def link_up(self):
        self.tunnel = subprocess.Popen(
            [*LOGIN, "-N", "-o", "ExitOnForwardFailure=yes", "-o", "ServerAliveInterval=5",
             "-L", f"127.0.0.1:{self.port}:127.0.0.1:{self.far_port}", self.options.host],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        for _ in range(200):
            with socket.socket() as probe:
                if probe.connect_ex(("127.0.0.1", self.port)) == 0:
                    return
            if self.tunnel.poll() is not None:
                break
            time.sleep(0.1)
        raise RuntimeError("fixture: the test tunnel did not open")

    def link_down(self):
        self.tunnel.kill()
        self.tunnel.wait()

    def serve(self):
        n = 0
        while self.tunnel:
            n += 1
            question = self.root / f"rpc/{n}.ask"
            while not question.exists():
                if not self.tunnel:
                    return
                time.sleep(0.01)
            line = question.read_text()
            name = json.loads(line)[0]
            try:
                if name in ("link_up", "link_down"):
                    answer = [True, getattr(self, name)()]
                else:
                    answer = [True, None] if name == "close" else self.exchange(line)
            except Exception as error:
                answer = [False, str(error)]
            temp = question.with_suffix(".new")
            temp.write_text(json.dumps(answer))
            temp.rename(question.with_suffix(".done"))

    def close(self):
        """End the far end first, then the tunnel. True when the other computer reports a clean case."""
        if self.tunnel:
            tunnel, self.tunnel = self.tunnel, None
            tunnel.kill()
            tunnel.wait()
        self.relay.stdin.close()
        last = [line for line in self.relay.stdout if line.strip()]
        self.relay.wait(timeout=60)
        self.report = json.loads(last[-1]) if last else {}
        self.options.far_reports.append(self.report)
        left = remote(self.options.host, f"rmdir {shlex.quote(self.scratch)} && echo gone").strip()
        return bool(self.report.get("ok")) and self.report.get("cleanup") == "clean" and left == "gone"


def remote(host, command, data=None):
    done = subprocess.run([*LOGIN, host, command], input=data, stdin=None if data else subprocess.DEVNULL, capture_output=True, timeout=300)
    if done.returncode:
        raise RuntimeError(f"fixture: {command[:80]} on {host}: {done.stderr.decode()[-300:]}")
    return done.stdout.decode()


# Read-only facts that must be the same before and after, on either computer. No file under ~/.ssh is opened.
FACTS = r"""
import glob, hashlib, json, os, subprocess
def out(*a):
    return subprocess.run(a, capture_output=True, text=True).stdout
def meta(path):
    try:
        s = os.stat(path); return [s.st_size, s.st_mtime_ns]
    except OSError:
        return None
home = os.path.expanduser("~")
pids = sorted(set(out("/usr/sbin/lsof", "-nP", "-t", "-iTCP:9900", "-sTCP:LISTEN").split()))
listen = {tuple(line.split()[i] for i in (0, 1, 8)) for line in out("/usr/sbin/lsof", "-nP", "-iTCP", "-sTCP:LISTEN").splitlines()[1:]}
print(json.dumps({
    "port_9900": [out("/bin/ps", "-o", "pid=,lstart=", "-p", p).strip() for p in pids],
    "ssh_folder": {p: meta(p) for p in sorted(glob.glob(home + "/.ssh/*"))},
    "nodes": meta(home + "/.team-agent/nodes.json"),
    "installed": meta(home + "/.local/bin/team-agent"),
    "proxy": hashlib.sha256(out("/usr/sbin/scutil", "--proxy").encode()).hexdigest(),
    "listeners": sorted(row for row in listen if row[0] in ("ssh", "sshd", "team-agent")),
    "leftovers": sorted(glob.glob("/private/tmp/m54x-*")),
}))
"""


def facts(host=None):
    if host:
        return json.loads(remote(host, "/usr/bin/python3 -I -", FACTS.encode()))
    return json.loads(subprocess.run([sys.executable, "-I", "-"], input=FACTS, capture_output=True, text=True, check=True).stdout)


def pack(options):
    """The suite and both builds, as one archive for the other computer."""
    tests = suite.SUITE.parents[1]
    files = [f"e2e/offline/{p.name}" for p in sorted(suite.SUITE.iterdir()) if p.is_file()]
    files += [f"fixtures/m52/{p.name}" for p in sorted((tests / "fixtures/m52").glob("*.py"))]
    subprocess.run(["/usr/bin/tar", "-czf", str(options.local / "suite.tgz"), "-C", str(tests), *files],
                   env={"COPYFILE_DISABLE": "1"}, check=True, timeout=60)
    remote(options.host, f"mkdir {options.stage}/tests && tar -xzf - -C {options.stage}/tests", (options.local / "suite.tgz").read_bytes())
    for name in ("bin", "old"):
        data = getattr(options, name).read_bytes()
        there = remote(options.host, f"cat > {options.stage}/{name} && chmod 555 {options.stage}/{name} && shasum -a 256 {options.stage}/{name}", data)
        if there.split()[0] != hashlib.sha256(data).hexdigest():
            raise RuntimeError(f"fixture: {name} arrived damaged")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--old", type=Path, required=True)
    parser.add_argument("--host", default="macmini")
    parser.add_argument("--case", action="append", help="default: every case, after the control on the baseline")
    parser.add_argument("--timeout", type=int, default=600)
    parser.add_argument("--far", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--scratch", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.far:
        return far(args)
    if os.uname().nodename == remote(args.host, "uname -n").strip():
        parser.error("--host must be another computer; one host is the node_return lane")
    cases = args.case or suite.SUITE.joinpath("node_return.cases").read_text().split()
    before = facts(), facts(args.host)
    rows = []
    with tempfile.TemporaryDirectory(prefix="m54x-", dir="/private/tmp") as local:
        args.local, args.far_reports = Path(local), []
        args.stage = remote(args.host, "mktemp -d /private/tmp/m54x-XXXXXX").strip()
        try:
            pack(args)
            # The baseline goes first over the same link: if it fails, nothing below says anything about the candidate.
            for binary, case in [(args.old, "control"), *((args.bin, case) for case in cases)]:
                spec = SimpleNamespace(bin=binary, old=args.old, tools=None, prefix=[], scratch=local, timeout=args.timeout,
                                       peer=lambda root: Link(root, args))
                row = suite.run("node_return", case, spec)
                row.update(baseline=binary is args.old, far=args.far_reports[-1] if args.far_reports else None)
                rows.append(row)
                say(row)
                if len(rows) == 1 and not row["ok"]:
                    break
            args.local.joinpath("suite.tgz").unlink()
        finally:
            remote(args.host, f"rm -rf {shlex.quote(args.stage)}")
    after = facts(), facts(args.host)
    changed = {side: [k for k in a if a[k] != b[k]] for side, a, b in zip(("here", "there"), before, after) if a != b}
    say({"hosts": [os.uname().nodename, args.host], "unchanged": not changed, "changed": changed,
         "binary_sha256": hashlib.sha256(args.bin.read_bytes()).hexdigest()})
    return int(bool(changed) or len(rows) != len(cases) + 1 or not all(r["ok"] for r in rows))


if __name__ == "__main__":
    sys.exit(main())
