"""backend:e2e-offline-claude-stream-worker. Opt in on the isolated macOS test host only.

Runs the `claude_stream` lane through run.py: the real Claude Code 2.1.353 in stream-json mode, with a
loopback mock model reached only through its private settings.json.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from unittest import SkipTest

CASES = {"round-trip", "busy", "permission", "bypass", "restart"}


def test_e2e_offline_claude_stream_worker():
    if not os.environ.get("TEAM_AGENT_OFFLINE_BIN"):
        raise SkipTest("set TEAM_AGENT_OFFLINE_BIN on the isolated macOS host")
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    binary = Path(os.environ["TEAM_AGENT_OFFLINE_BIN"]).resolve(strict=True)
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    script = Path(__file__).resolve().parents[1] / "run.py"
    with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="m52-") as tmp:
        result = subprocess.run([sys.executable, "-IB", str(script), "--provider", "claude_stream", "--bin", str(binary),
                                 "--tools", os.environ["TEAM_AGENT_OFFLINE_TOOLS"], "--scratch", tmp, "--timeout", "240"],
                                env={"HOME": tmp, "PATH": "/usr/bin:/bin"}, stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE)
        assert not any(Path(tmp).iterdir()), "fixture residue"
    rows = [json.loads(line) for line in result.stdout.split(b"\n") if line]
    failures = [(r["scenario"], r.get("error"), r.get("cleanup")) for r in rows if not r["ok"]]
    assert result.returncode == 0 and not failures, failures
    assert len(rows) == len(CASES) and {r["scenario"] for r in rows} == CASES
    for row in rows:
        assert row["cleanup"] == "clean" and row["binary_sha256"] == digest, row["scenario"]
        assert row["version"].startswith("2.1.353"), row["version"]
        proof = row["egress"]
        assert proof["loopback"] == 204 and proof["dns"] == "EAI_NONAME" and proof["ps"]
        assert all(proof[k] == "EPERM" for k in ("bind", "other_port", "tcp", "udp"))
        assert row["stop"]["ok"] and row["settings_unchanged"], row["scenario"]
    by = {r["scenario"]: r for r in rows}
    assert by["round-trip"]["model_turns"] == [1] and by["round-trip"]["retry"]["duplicate"]
    assert by["busy"]["model_turns"] == [1, 2, 3]
    assert by["permission"]["write"] == {"error": True, "exists": False}
    assert by["bypass"]["write"] == {"error": False, "exists": True}
    assert by["restart"]["model_turns"] == [1, 3] and by["restart"]["resumed"]
    if "--json" in sys.argv:
        print(json.dumps(rows))


if __name__ == "__main__":
    test_e2e_offline_claude_stream_worker()
    if "--json" not in sys.argv:
        print("PASS test_e2e_offline_claude_stream_worker: 5 clean cases")
