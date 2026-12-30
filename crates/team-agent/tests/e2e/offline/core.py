"""Sandbox-side API for individual lanes. Invoked by run.py only."""
import errno
import http.client
import importlib
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import subprocess
import sys
import time

from wire import Wire


# Lanes older than the NATIVE declaration. New lanes declare it in their own file.
UNDECLARED = {"pi_rpc": "pi", "nested_rpc": "pi", "pi_frame": "pi", "claude_startup": "claude", "claude_resume": "claude",
              "codex_protocol": "codex", "structured": "codex", "renewal": "codex"}


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def checked_base(value, port):
    if value != f"http://127.0.0.1:{port}":
        raise ValueError("absent or unpinned model origin")
    return value


def egress(port):
    """Run inside tmux, including the descendant shell's environment and inherited policy."""
    before = time.monotonic()
    proof = {}
    require(not any(k.lower().endswith(("proxy", "token", "api_key")) for k in os.environ),
            "inherited proxy or credential")
    for origin in (None, "", "https://example.com", f"http://127.0.0.1:{port-1}"):
        try:
            checked_base(origin, port)
        except ValueError:
            continue
        raise RuntimeError("untrusted origin accepted")
    proof["invalid_origins_rejected"] = 4
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp, socket.socket() as listener:
        for key, probe in (
                ("bind", lambda: listener.bind(("0.0.0.0", 0))),
                ("other_port", lambda: socket.create_connection(("127.0.0.1", port-1), 1)),
                ("tcp", lambda: socket.create_connection(("1.1.1.1", 443), 1)),
                ("udp", lambda: udp.connect(("1.1.1.1", 53)))):
            try:
                probe()
            except OSError as exc:
                require(exc.errno == errno.EPERM, key + " not denied by policy")
                proof[key] = "EPERM"
            else:
                raise RuntimeError(key + " reachable")
    try:
        socket.getaddrinfo("example.com", 443)
    except socket.gaierror as exc:
        require(exc.errno == socket.EAI_NONAME, "unexpected DNS error")
        proof["dns"] = "EAI_NONAME"
    else:
        raise RuntimeError("DNS reachable")
    proof["negative_ms"] = round((time.monotonic() - before) * 1000, 2)
    require(proof["negative_ms"] < 1000, "egress denial too slow")
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
    c.request("GET", "/health")
    proof["loopback"] = c.getresponse().status
    c.close()
    require(proof["loopback"] == 204, "mock unreachable")
    pid = str(os.getpid())
    proof["ps"] = subprocess.check_output([PS, "-p", pid, "-o", "pid="], text=True).strip() == pid
    require(proof["ps"], "cannot inspect own process")
    return proof


# The harness's own copy of ps (see run.py). Not on the `pi` lane's PATH, so name it by path.
PS = str(Path(__file__).resolve().parents[1] / "ps/ps")


class Case:
    def __init__(self, wire, scenario):
        self.wire = wire
        self.scenario = scenario
        self.root = Path.cwd()
        self.work = self.root / "w"
        self.env = dict(os.environ)
        self.token = secrets.token_hex(6)
        self.socket = self.root / "cli"
        host, self.port = wire.server_address
        self.base = checked_base(f"http://{host}:{self.port}", self.port)
        self.report = {}

    def call(self, *args, check=True, timeout=30):
        if args[0] == "ps":
            args = (PS, *args[1:])
        out = subprocess.run(args, env=self.env, cwd=self.work, text=True,
                             stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout)
        if check:
            self.wire.check()
            require(out.returncode == 0, f"{Path(args[0]).name} exit {out.returncode}")
        return out.stdout.strip()

    def tmux(self, *args, endpoint=None, check=True):
        path = Path(endpoint or self.socket).resolve()
        require(self.root in path.parents, "foreign tmux socket")
        return self.call("tmux", "-f", "/dev/null", "-S", str(path), *args, check=check, timeout=6)

    def wait(self, probe, description, timeout=25):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            self.wire.check()
            value = probe()
            if value:
                return value
            time.sleep(0.05)
        raise TimeoutError(description)

    def preflight(self):
        self.tmux("new-session", "-d", "-s", "gate", sys.executable, "-BsES",
                  str(self.root / "code/core.py"), "gate", str(self.port), endpoint=self.root / "gate")
        path = self.root / "gate.json"
        self.wait(path.exists, "egress preflight failed", 6)
        proof = self.report["egress"] = json.loads(path.read_text())
        require("failure" not in proof, "egress preflight refused")

    def close(self):
        sockets = [self.socket, self.root / "gate", *(self.root / "t").glob("tmux-*/*")]
        for endpoint in sockets:
            if endpoint.is_socket():
                self.tmux("kill-server", endpoint=endpoint, check=False)


def deadline(signum, frame):
    raise TimeoutError("case deadline exceeded")


def main(name, fd, scenario="smoke"):
    if name == "gate":
        temp = Path("../gate.tmp")
        try:
            proof = egress(fd)
        except RuntimeError as error:
            proof = {"failure": str(error)}
        temp.write_text(json.dumps(proof))
        temp.rename("../gate.json")
        return
    signal.signal(signal.SIGTERM, deadline)
    wire = Wire(fd)
    case = Case(wire, scenario)
    report = case.report
    try:
        case.preflight()
        if name != "egress":
            report["candidate"] = case.call("team-agent", "--version")
            lane = importlib.import_module(name)
            native = getattr(lane, "NATIVE", UNDECLARED.get(name, name))
            if native:  # None: the lane installs a scripted peer itself
                report["version"] = case.call(native, "--version")
            lane.run(case)
        wire.check()
        report["ok"] = True
    except Exception as error:
        reason = type(error).__name__
        if isinstance(error, (RuntimeError, TimeoutError, AssertionError)):
            reason += ": " + str(error)
        report.update(ok=False, error=reason, wire=wire.diagnostic())
    finally:
        case.close()
        wire.shutdown()
        wire.server_close()
    report["requests"] = len(wire.records)
    Path("result.json").write_text(json.dumps(report))


if __name__ == "__main__":
    main(sys.argv[1], int(sys.argv[2]), *sys.argv[3:])
