"""cli:e2e-commands-node-replies-arrive-in-the-local-leaders-conversation. Opt in on the isolated macOS test host only.

Runs the `node_return` lane: a real Pi leader and a real Pi worker, two homes and a real loopback OpenSSH server.
One host does not prove a cross-computer network, sleep or version differences between two machines.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from unittest import SkipTest

SUITE = Path(__file__).resolve().parents[1]


def test_e2e_offline_node_return():
    if not os.environ.get("TEAM_AGENT_OFFLINE_BIN") or not os.environ.get("TEAM_AGENT_OFFLINE_OLD"):
        raise SkipTest("set TEAM_AGENT_OFFLINE_BIN and TEAM_AGENT_OFFLINE_OLD (1650860e) on the isolated macOS host")
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    binary, old = (Path(os.environ["TEAM_AGENT_OFFLINE_" + k]).resolve(strict=True) for k in ("BIN", "OLD"))
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="m54-") as tmp:
        result = subprocess.run([sys.executable, "-IB", str(SUITE / "run.py"), "--provider", "node_return", "--bin", str(binary),
                                 "--old", str(old), "--scratch", tmp, "--timeout", "600"],
                                env={"HOME": tmp, "PATH": "/usr/bin:/bin"}, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
        assert not any(Path(tmp).iterdir()), "fixture residue"
    rows = {r["scenario"]: r for r in map(json.loads, result.stdout.splitlines())}
    failures = [(name, r.get("error"), r.get("cleanup")) for name, r in rows.items() if not r["ok"]]
    assert result.returncode == 0 and not failures, failures
    assert set(rows) == set((SUITE / "node_return.cases").read_text().split())
    for name, row in rows.items():
        assert row["cleanup"] == "clean" and row["binary_sha256"] == digest and row["failures"] == [], name
    if "--json" in sys.argv:
        print(json.dumps(list(rows.values())))


if __name__ == "__main__":
    test_e2e_offline_node_return()
    if "--json" not in sys.argv:
        print("PASS test_e2e_offline_node_return")
