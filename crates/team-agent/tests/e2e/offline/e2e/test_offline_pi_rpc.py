"""backend:e2e-offline-pi-rpc-team. Opt in on the isolated macOS test host only."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from unittest import SkipTest


def test_e2e_offline_pi_rpc_team():
    if not os.environ.get("TEAM_AGENT_OFFLINE_BIN"):
        raise SkipTest("set TEAM_AGENT_OFFLINE_BIN on the isolated macOS host")
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    binary = Path(os.environ["TEAM_AGENT_OFFLINE_BIN"]).resolve(strict=True)
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    script = Path(__file__).resolve().parents[1] / "run.py"
    with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="rpc-") as tmp:
        result = subprocess.run([sys.executable, "-IB", str(script), "--provider", "pi_rpc",
                                 "--bin", str(binary), "--tools", os.environ["TEAM_AGENT_OFFLINE_TOOLS"],
                                 "--scratch", tmp], env={"HOME": tmp, "PATH": "/usr/bin:/bin"},
                                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
        rows = [json.loads(line) for line in result.stdout.split(b"\n") if line]
        assert not any(Path(tmp).iterdir()), "fixture residue"
        assert result.returncode == 0, [(r["scenario"], r.get("error"), r.get("cleanup"))
                                        for r in rows if not r["ok"]]
    cases = {r["scenario"]: r for r in rows}
    expected = {"cold-0", "cold-100", "cold-500", "instant", "busy", "reconnect", "restart",
                "faults", "tui-leader", "tui-worker", "tui-both"}
    assert set(cases) == expected and len(rows) == len(expected)
    assert len({r["campaign"] for r in rows}) == len(rows)
    for name, row in cases.items():
        assert row["ok"] and row["lane"] == "pi_rpc" and row["version"] == "1.8.0"
        assert row["binary_sha256"] == digest and row["cleanup"] == "clean"
        proof = row["egress"]
        assert proof["loopback"] == 204 and proof["dns"] == "EAI_NONAME" and proof["ps"]
        assert all(proof[k] == "EPERM" for k in ("bind", "other_port", "tcp", "udp"))
        assert row["requests"] >= 5 and row["stop_verified"] and row["host_closed"]
        assert row["rpc_seats"] == 2 - int(name in ("tui-worker", "tui-both")) - int(name in ("tui-leader", "tui-both"))
        assert row["round_trips"] >= 1 and row["business_keys"] == 0 and row["tools_verified"]
        if name.startswith("cold-"):
            assert 0 <= row["start_to_send_ms"] - int(name.split("-")[1]) < 25
        if name not in ("tui-leader", "tui-both"):
            assert row["provider_exit"] == 143 and row["leader_resumed"]  # direct SIGTERM, not stdin EOF
    assert cases["instant"]["first_tool_ms"] < 100 and cases["instant"]["reported"]
    assert cases["instant"]["cursor_wait"]
    busy = cases["busy"]
    assert busy["round_trips"] == 2 and set(busy["queued"]) == {"leader", "echo"}
    assert set(cases["reconnect"]["frame_checks"]) == {"leader", "echo"}
    assert len(set(cases["restart"]["generations"])) == 3 and cases["restart"]["round_trips"] == 3
    assert cases["restart"]["missing_history_refused"]
    assert set(cases["faults"]["refused"]) == {"endpoint", "generation", "birth", "owner_epoch"}
    assert cases["faults"]["same_ref"] and cases["faults"]["uncertain_once"]
    if "--json" in sys.argv:
        print(json.dumps(rows))


if __name__ == "__main__":
    test_e2e_offline_pi_rpc_team()
    if "--json" not in sys.argv:
        print("PASS test_e2e_offline_pi_rpc_team: 11 clean Pi 1.8.0 cases")
