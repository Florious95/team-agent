"""cli:e2e-commands-the-leader-runs-a-team-on-another-computer-over-ssh. Opt in on the isolated macOS test host only.

Runs the `ssh_node` lane: a real loopback OpenSSH server with throwaway keys, two homes and fake teammates.
Loopback does not prove a cross-machine network, version skew, a real login environment, provider login or keychain access.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from unittest import SkipTest

CASES = {"control", "journey", "refusals", "disconnect", "pane-led"}


def test_e2e_offline_ssh_node():
    if not os.environ.get("TEAM_AGENT_OFFLINE_BIN"):
        raise SkipTest("set TEAM_AGENT_OFFLINE_BIN on the isolated macOS host")
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    binary = Path(os.environ["TEAM_AGENT_OFFLINE_BIN"]).resolve(strict=True)
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    script = Path(__file__).resolve().parents[1] / "run.py"
    with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="m53-") as tmp:
        result = subprocess.run([sys.executable, "-IB", str(script), "--provider", "ssh_node", "--bin", str(binary),
                                 "--scratch", tmp, "--timeout", "300"], env={"HOME": tmp, "PATH": "/usr/bin:/bin"},
                                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
        assert not any(Path(tmp).iterdir()), "fixture residue"
    rows = {r["scenario"]: r for r in map(json.loads, result.stdout.splitlines())}
    failures = [(name, r.get("error"), r.get("cleanup")) for name, r in rows.items() if not r["ok"]]
    assert result.returncode == 0 and not failures, failures
    assert set(rows) == CASES
    for name, row in rows.items():
        assert row["cleanup"] == "clean" and row["binary_sha256"] == digest and row["connections"] >= 1, name
        assert name == "control" or row["local_untouched"], name
    if "--json" in sys.argv:
        print(json.dumps(list(rows.values())))


if __name__ == "__main__":
    test_e2e_offline_ssh_node()
    if "--json" not in sys.argv:
        print("PASS test_e2e_offline_ssh_node: 5 clean cases")
