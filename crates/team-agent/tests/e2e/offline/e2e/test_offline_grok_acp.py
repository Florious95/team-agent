"""backend:e2e-offline-grok-acp-worker. Opt in on the isolated macOS test host only."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from unittest import SkipTest


TURNS = {"core": 1, "busy": 3, "refuse": 2, "bypass": 1, "restart": 2}


def test_e2e_offline_grok_acp_worker():
    if not os.environ.get("TEAM_AGENT_OFFLINE_BIN"):
        raise SkipTest("set TEAM_AGENT_OFFLINE_BIN on the isolated macOS host")
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    binary = Path(os.environ["TEAM_AGENT_OFFLINE_BIN"]).resolve(strict=True)
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    script = Path(__file__).resolve().parents[1] / "run.py"
    with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="grok-") as tmp:
        result = subprocess.run([sys.executable, "-IB", str(script), "--provider", "grok_acp",
                                 "--bin", str(binary), "--tools", os.environ["TEAM_AGENT_OFFLINE_TOOLS"],
                                 "--prefix", os.environ["TEAM_AGENT_OFFLINE_GROK"], "--scratch", tmp],
                                env={"HOME": tmp, "PATH": "/usr/bin:/bin"},
                                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
        rows = [json.loads(line) for line in result.stdout.split(b"\n") if line]
        assert not any(Path(tmp).iterdir()), "fixture residue"
        assert result.returncode == 0, [(r["scenario"], r.get("error"), r.get("cleanup"))
                                        for r in rows if not r["ok"]]
    assert {r["scenario"]: len(r["model_turns"]) for r in rows} == TURNS and len(rows) == len(TURNS)
    for row in rows:
        assert row["ok"] and row["lane"] == "grok_acp" and row["version"].startswith("grok 2.0.25 ")
        assert row["binary_sha256"] == digest and row["cleanup"] == "clean" and row["stop_verified"]
        proof = row["egress"]
        assert proof["loopback"] == 204 and proof["dns"] == "EAI_NONAME" and proof["ps"]
        assert all(proof[k] == "EPERM" for k in ("bind", "other_port", "tcp", "udp"))
    if "--json" in sys.argv:
        print(json.dumps(rows))


if __name__ == "__main__":
    test_e2e_offline_grok_acp_worker()
    if "--json" not in sys.argv:
        print("PASS test_e2e_offline_grok_acp_worker: 5 clean Grok 2.0.25 cases")
