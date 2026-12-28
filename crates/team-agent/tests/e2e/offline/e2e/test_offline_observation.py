"""cli:e2e-observation-the-leader-finds-registered-leaders-and-live-endpoints. Opt in on the isolated macOS test host only.

Runs the `observation` lane: real Pi 1.8.0 leaders ask `leaders` and `locate` with their own shell tool.
The measured size is the tool result inside the next model request.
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
LIMIT = 8192


def test_e2e_offline_observation():
    if not os.environ.get("TEAM_AGENT_OFFLINE_BIN"):
        raise SkipTest("set TEAM_AGENT_OFFLINE_BIN on the isolated macOS host")
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    binary = Path(os.environ["TEAM_AGENT_OFFLINE_BIN"]).resolve(strict=True)
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="m75-") as tmp:
        result = subprocess.run([sys.executable, "-IB", str(SUITE / "run.py"), "--provider", "observation",
                                 "--bin", str(binary), "--scratch", tmp, "--timeout", "300"],
                                env={"HOME": tmp, "PATH": "/usr/bin:/bin"}, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
        assert not any(Path(tmp).iterdir()), "fixture residue"
    rows = {r["scenario"]: r for r in map(json.loads, result.stdout.splitlines())}
    failures = [(name, r.get("error"), r.get("cleanup")) for name, r in rows.items() if not r["ok"]]
    assert result.returncode == 0 and not failures, failures
    assert set(rows) == {"leaders", "locate"} == set((SUITE / "observation.cases").read_text().split())
    for name, row in rows.items():
        assert row["version"] == "1.8.0" and row["binary_sha256"] == digest and row["cleanup"] == "clean", name
        assert row["failures"] == [] and row["leaders_closed"], name
        proof = row["egress"]
        assert proof["loopback"] == 204 and all(proof[k] == "EPERM" for k in ("bind", "other_port", "tcp", "udp")), name
        assert row["sizes"] and all(0 < size <= LIMIT for size in row["sizes"].values()), (name, row["sizes"])
    assert rows["leaders"]["seeded"] == {"temporary": 1300, "others": 63} and rows["leaders"]["temporary_left"] == 0
    assert rows["locate"]["restarted_seat_answered"]
    if "--json" in sys.argv:
        print(json.dumps(list(rows.values())))


if __name__ == "__main__":
    test_e2e_offline_observation()
    if "--json" not in sys.argv:
        print("PASS test_e2e_offline_observation: 2 clean Pi 1.8.0 cases")
