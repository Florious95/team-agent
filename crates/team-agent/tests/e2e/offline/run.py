"""Explicit macOS entry point. Never import a lane outside its sandbox."""
import argparse
import ast
import concurrent.futures
import hashlib
import json
import os
from pathlib import Path
import pwd
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time

SUITE = Path(__file__).resolve().parent
# `--provider all`: the every-round matrix. Other lanes are named explicitly.
ROUND = ("pi", "claude", "codex")


def lanes(folder=SUITE):
    """Lane name -> its private directories. Lanes are read here, never imported."""
    found = {}
    for path in sorted(folder.glob("*.py")):
        body = ast.parse(path.read_text()).body
        if path.name in ("run.py", "core.py") or not any(
                isinstance(node, ast.FunctionDef) and node.name == "run" for node in body):
            continue
        dirs = next((ast.literal_eval(node.value) for node in body if isinstance(node, ast.Assign)
                     and any(isinstance(t, ast.Name) and t.id == "DIRS" for t in node.targets)), ())
        if any(not d or d.startswith(".") or Path(d).name != d for d in dirs):
            raise ValueError(f"DIRS of {path.stem} must be plain directory names")
        found[path.stem] = tuple(dirs)
    return found


def owned(root):
    # Match just fixture cwd/executable users, not a process-name pattern.
    result = subprocess.run(["/usr/sbin/lsof", "-nPt", "-a", "-d", "cwd,txt", "+D", str(root)],
                            env={}, capture_output=True, text=True, timeout=10)
    if result.stderr or result.returncode not in (0, 1):
        raise RuntimeError("cannot verify fixture processes")
    return {int(pid) for pid in result.stdout.split()}


def reap(root):
    forced = False
    for sig in (None, signal.SIGTERM, signal.SIGKILL):
        pending = owned(root)
        if not pending:
            return not forced
        if sig:
            forced = True
            for pid in pending:
                # Confirm this PID is still using the private tree before signalling.
                if pid in owned(root):
                    try:
                        os.kill(pid, sig)
                    except ProcessLookupError:
                        pass
        time.sleep(0.5)
    if owned(root):
        raise RuntimeError("fixture processes remain")
    return False


def launch(root, name, scenario, args):
    for d in ("h", "w", "t", "bin", "code", "agenda", "pi", "claude", "codex", *lanes().get(name, ())):
        (root / d).mkdir(mode=0o700)
    peers = SUITE.parents[1] / "fixtures/m52"  # scripted protocol peers, for lanes that use one
    for path in [*SUITE.glob("*.sb"), *SUITE.glob("*.py"), *peers.glob("*.py")]:
        shutil.copyfile(path, root / "code" / path.name)
    # Seatbelt refuses setuid /bin/ps. Same system binary, strictly fewer privileges.
    for src, dest in [("/bin/ps", "ps"), (args.bin, "team-agent")]:
        if src:
            copy = root / "bin" / dest
            shutil.copyfile(src, copy)
            copy.chmod(0o555)
    py = Path(sys.executable).resolve()
    tools = args.tools.resolve() if args.tools else root / "bin"
    if not tools.is_dir() or (args.tools and (tools.name != ".bin" or tools.parent.name != "node_modules")):
        raise ValueError("--tools must be the isolated npm node_modules/.bin")
    home = Path(pwd.getpwuid(os.getuid()).pw_dir).resolve()
    prefixes = [p.resolve(strict=True) for p in args.prefix]
    if len(prefixes) > 2 or any(p in (home, *home.parents) for p in prefixes):
        raise ValueError("--prefix: at most two private install directories, never the home directory")
    private = "".join(f"{p / d}:" for p in prefixes for d in ("bin", ".local/bin") if (p / d).is_dir())
    env = dict(HOME=str(root / "h"), USER="fixture", LANG="en_US.UTF-8", SHELL="/bin/sh",
               TERM="xterm-256color", TMPDIR=str(root / "t"), TMUX_TMPDIR=str(root / "t"),
               PATH=f"{root}/bin:{private}{tools}:/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin",
               TEAM_AGENT_TEST_TMP=str(root / "t"), TEAM_AGENT_AGENDA_RUNTIME_DIR=str(root / "agenda"),
               XDG_CONFIG_HOME=str(root / "h/config"), XDG_CACHE_HOME=str(root / "h/cache"),
               npm_config_offline="true")
    # Bind once; hand the existing listener to the sandbox. No process inside has
    # permission to open a TCP listener, even on a wildcard or another loopback port.
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(16)
        host, port = listener.getsockname()
        if host != "127.0.0.1":
            raise RuntimeError("unsafe listener")
        if py.parent.parent in (home, *home.parents):
            raise RuntimeError("Python read grant would expose the home directory")
        params = dict(BASE=root, REAL=home,
                      PYTHON=py.parent.parent, TOOLS=tools.parent, DEST=f"localhost:{port}",
                      **{f"PREFIX{i}": p for i, p in enumerate((prefixes + [root, root])[:2], 1)})
        profile = "code/pin.sb"
        if uds(name, scenario):
            # Only `--listen` cases get the local-UDS delta; stdio cases keep strict pin.sb.
            params["DAEMON"] = DAEMON
            profile = "code/pin-uds.sb"
        cmd = ["/usr/bin/sandbox-exec"]
        for key, value in params.items():
            cmd.extend(["-D", f"{key}={value}"])
        cmd.extend(["-f", profile, str(py), "-BsES", "code/core.py", name, str(listener.fileno()), scenario])
        child = subprocess.Popen(cmd, cwd=root, env=env, pass_fds=(listener.fileno(),),
                                 stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                 stderr=subprocess.DEVNULL, start_new_session=True)
        listener.close()
        timed_out = False
        try:
            status = child.wait(timeout=args.timeout)
        except subprocess.TimeoutExpired:
            timed_out = True
            child.terminate()  # allow the sandbox driver to close its tmux servers
            try:
                child.wait(timeout=10)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait()
            if not (root / "result.json").exists():
                raise RuntimeError("case deadline exceeded")
            status = child.returncode
        if status or not (root / "result.json").exists():
            raise RuntimeError(f"sandbox driver exited {status} without report")
    report = json.loads((root / "result.json").read_text())
    if timed_out:
        report.update(ok=False, error="case deadline exceeded")
    if args.bin:
        report["binary_sha256"] = hashlib.sha256((root / "bin/team-agent").read_bytes()).hexdigest()
    return report


# codex 0.179.0 `app-server --listen unix://P` makes P a symlink to a <sha256> socket here (outside
# CODEX_HOME) plus a <sha256>.lock; a server killed after SIGTERM leaves its socket behind.
DAEMON = f"/private/tmp/codex-daemon-{os.getuid()}"


def uds(name, scenario):
    return scenario.endswith("-uds")


def daemon_entries():
    try:
        return {p.name for p in Path(DAEMON).iterdir()}
    except FileNotFoundError:
        return None


def clean_daemon(before):
    """Remove only the lock and socket entries this case created; report anything else left behind."""
    after = daemon_entries()
    if after is None:
        return 0, []
    created = sorted(after - (before or set()))
    removed, left = 0, []
    for entry in created:
        path = Path(DAEMON) / entry
        if not path.is_symlink() and (entry.endswith(".lock") and path.is_file() or path.is_socket()):
            path.unlink()
            removed += 1
        else:
            left.append(entry)
    if before is None and not any(Path(DAEMON).iterdir()):
        Path(DAEMON).rmdir()
    return removed, left


def run(name, scenario, args):
    started = time.monotonic()
    result = {"ok": False}
    daemon_before = daemon_entries() if uds(name, scenario) else None
    try:
        with tempfile.TemporaryDirectory(prefix="m35-", dir=args.scratch) as temp:
            root = Path(temp).resolve()
            try:
                result = launch(root, name, scenario, args)
            finally:
                if reap(root):
                    result["cleanup"] = "clean"
                else:
                    result.update(ok=False, cleanup="forced cleanup required")
    except Exception as error:
        result.update(ok=False, error=str(error))
    if uds(name, scenario):
        removed, left = clean_daemon(daemon_before)
        result.update(daemon_locks_removed=removed, daemon_residue=left)
        if left:
            result.update(ok=False, cleanup="daemon residue: " + ",".join(left))
    result.update(lane=name, scenario=scenario, seconds=round(time.monotonic() - started, 3))
    return result


def lane(name, args):
    # A lane may enumerate independent cold starts without importing its code on the host.
    manifest = Path(__file__).with_name(name + ".cases")
    if name == "pi_rpc":
        # Separate from the original 19-case / 21-flow matrix and its coverage guard.
        cases = ["cold-0", "cold-100", "cold-500", "instant", "busy", "reconnect", "restart",
                 "faults", "tui-worker", "tui-leader", "tui-both"]
    elif name == "nested_rpc":
        # M40: a Pi RPC seat leads a sub-team; `tui-sub` keeps that leader but makes sub-echo a TUI;
        # `restart` restarts the sub-team, `reclaim` restarts the parent seat and repairs the binding;
        # `hints` (M41) checks that the child's borrowed leader channel advertises no attach.
        cases = ["rpc", "tui-sub", "restart", "reclaim", "hints"]
    elif name == "renewal":
        # M41: a tmux-hosted structured leader renews from its own pane (Codex subject, Pi control).
        cases = ["codex-start", "codex-attached", "codex-retained", "pi-start", "pi-attached", "pi-retained"]
    else:
        cases = manifest.read_text().split() if manifest.exists() else ["smoke"]
    if not cases or len(cases) != len(set(cases)):
        raise ValueError(f"empty or duplicated case list for {name}")
    if args.case:
        if args.case not in cases:
            raise ValueError(f"unknown case {args.case} for {name}")
        cases = [args.case]
    return [run(name, scenario, args) for scenario in cases]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--provider", choices=(*lanes(), "all"))
    mode.add_argument("--self-test", action="store_true")
    parser.add_argument("--bin", type=Path, help="exact candidate executable, never resolved via PATH")
    parser.add_argument("--tools", type=Path, help="private npm node_modules/.bin")
    parser.add_argument("--prefix", type=Path, action="append", default=[],
                        help="private install directory of a client outside --tools, read-only (repeatable)")
    parser.add_argument("--scratch", default="/private/tmp")
    parser.add_argument("--case", help="run one case of the lane; separate invocations may run in parallel")
    parser.add_argument("--timeout", type=int, default=120)
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("macOS sandbox-exec is mandatory")
    if args.provider and (not args.bin or not os.access(args.bin, os.X_OK)):
        parser.error("provide a built candidate via --bin")
    chosen = ROUND if args.provider == "all" else [args.provider or "egress"]
    with concurrent.futures.ThreadPoolExecutor(len(chosen)) as pool:
        reports = [r for group in pool.map(lambda name: lane(name, args), chosen) for r in group]
    for report in reports:
        print(json.dumps(report, ensure_ascii=False), flush=True)
    return int(not all(r["ok"] for r in reports))


if __name__ == "__main__":
    sys.exit(main())
