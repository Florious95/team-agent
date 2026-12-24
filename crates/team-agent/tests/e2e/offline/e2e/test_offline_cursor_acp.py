"""backend:e2e-offline-cursor-acp-worker. Opt in on the isolated macOS test host only.

TEAM_AGENT_OFFLINE_CURSOR and TEAM_AGENT_OFFLINE_GROK name the private installs of the legacy
Cursor CLI and of the merged Grok build. Neither is logged in. Real and scripted evidence are
printed apart, and a live Cursor turn is always reported as unverified.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from unittest import SkipTest

REAL = {"real-login", "real-unified"}
PEER = {"peer-cycle", "peer-busy", "peer-bounds", "peer-restart"}


def test_e2e_offline_cursor_acp_worker():
    if not os.environ.get("TEAM_AGENT_OFFLINE_BIN"):
        raise SkipTest("set TEAM_AGENT_OFFLINE_BIN on the isolated macOS host")
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    binary = Path(os.environ["TEAM_AGENT_OFFLINE_BIN"]).resolve(strict=True)
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    script = Path(__file__).resolve().parents[1] / "run.py"
    with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="m52-") as tmp:
        result = subprocess.run([sys.executable, "-IB", str(script), "--provider", "cursor_acp", "--bin", str(binary),
                                 "--prefix", os.environ["TEAM_AGENT_OFFLINE_CURSOR"], "--prefix", os.environ["TEAM_AGENT_OFFLINE_GROK"],
                                 "--scratch", tmp, "--timeout", "240"],
                                env={"HOME": tmp, "PATH": "/usr/bin:/bin"}, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
        rows = [json.loads(line) for line in result.stdout.split(b"\n") if line]
        assert not any(Path(tmp).iterdir()), "fixture residue"
    if "--json" in sys.argv:
        print(json.dumps(rows))
    failures = [(r["scenario"], r.get("error"), r.get("cleanup")) for r in rows if not r["ok"]]
    assert result.returncode == 0 and not failures, failures
    assert {r["scenario"] for r in rows} == REAL | PEER
    for row in rows:
        assert row["cleanup"] == "clean" and row["binary_sha256"] == digest and row["requests"] == 0, row["scenario"]
        assert row["egress"]["loopback"] == 204 and row["egress"]["dns"] == "EAI_NONAME", row["scenario"]
        assert row["live_turn"].startswith("unverified"), row["scenario"]
        assert row["evidence"] == ("real" if row["scenario"] in REAL else "scripted peer"), row["scenario"]


if __name__ == "__main__":
    test_e2e_offline_cursor_acp_worker()
    if "--json" not in sys.argv:
        print("PASS real program, no login: handshake and refusals (2 cases)")
        print("PASS scripted peer: full lifecycle (4 cases)")
        print("UNVERIFIED live Cursor turn: needs a login")
