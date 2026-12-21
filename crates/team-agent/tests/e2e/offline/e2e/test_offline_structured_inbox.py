"""backend:e2e-offline-structured-inbox-wakeup. Opt in on the isolated macOS test host only.

Runs two lanes through run.py: `codex_protocol` pins the codex 0.179.0 / Pi 1.8.0 facts the
channel depends on (a pass is not Team Agent evidence), and `structured` runs process-hosted
Pi RPC and Codex app-server leaders with tmux workers. An independent app-server proves the
external queue only; it says nothing about the Desktop App's polling or UI.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from unittest import SkipTest

ORACLE = {"busy", "queue", "writer", "identity", "socket-uds", "pi-extension"}
STRUCTURED = {"pi-process", "pi-busy", "codex-process-uds", "codex-busy-uds"}


def lane(script, provider, binary, tmp):
    result = subprocess.run([sys.executable, "-IB", str(script), "--provider", provider, "--bin", str(binary),
                             "--tools", os.environ["TEAM_AGENT_OFFLINE_TOOLS"], "--scratch", tmp, "--timeout", "240"],
                            env={"HOME": tmp, "PATH": "/usr/bin:/bin"}, stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE)
    rows = [json.loads(line) for line in result.stdout.split(b"\n") if line]
    return result.returncode, rows


def test_e2e_offline_structured_inbox_wakeup():
    if not os.environ.get("TEAM_AGENT_OFFLINE_BIN"):
        raise SkipTest("set TEAM_AGENT_OFFLINE_BIN on the isolated macOS host")
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    binary = Path(os.environ["TEAM_AGENT_OFFLINE_BIN"]).resolve(strict=True)
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    script = Path(__file__).resolve().parents[1] / "run.py"
    daemon = Path(f"/private/tmp/codex-daemon-{os.getuid()}")
    locks_before = set(daemon.glob("*.lock")) if daemon.is_dir() else set()
    with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="m39-") as tmp:
        code_o, oracle = lane(script, "codex_protocol", binary, tmp)
        code_s, structured = lane(script, "structured", binary, tmp)
        assert not any(Path(tmp).iterdir()), "fixture residue"
    locks_after = set(daemon.glob("*.lock")) if daemon.is_dir() else set()
    assert locks_after <= locks_before, f"listen-lock residue: {sorted(map(str, locks_after - locks_before))}"
    rows = oracle + structured
    failures = [(r["lane"], r["scenario"], r.get("error"), r.get("cleanup")) for r in rows if not r["ok"]]
    assert code_o == 0 and code_s == 0, failures
    by = {(r["lane"], r["scenario"]): r for r in rows}
    assert set(by) == {("codex_protocol", s) for s in ORACLE} | {("structured", s) for s in STRUCTURED}
    for (name, scenario), row in by.items():
        assert row["ok"] and row["cleanup"] == "clean" and row["binary_sha256"] == digest, (name, scenario)
        assert row["version"].endswith("0.179.0"), row["version"]
        proof = row["egress"]
        assert proof["loopback"] == 204 and proof["dns"] == "EAI_NONAME" and proof["ps"]
        assert all(proof[k] == "EPERM" for k in ("bind", "other_port", "tcp", "udp"))
        if scenario.endswith("-uds"):
            assert "daemon_locks_removed" in row, scenario
    o = {s: by[("codex_protocol", s)] for s in ORACLE}
    assert o["busy"]["busy_turn_start_steers"] and o["busy"]["steer_precondition"] and o["busy"]["interrupt_ms"] < 2000
    assert o["queue"]["queue_idle_starts"] and o["queue"]["queue_busy_follows"]
    assert "already has an active writer" in o["writer"]["active_writer"]
    assert o["identity"]["shell_thread_id"] and o["identity"]["mcp_meta_thread_id"]
    assert o["socket-uds"]["subscribers_only"] and o["socket-uds"]["stdin_eof_ignored"]
    assert o["socket-uds"]["remote_queue_ms"] < 2000
    assert o["pi-extension"]["pi_idle_follow_starts"] and o["pi-extension"]["pi_steer_before_follow"]
    assert o["pi-extension"]["pi_direct_exposure"] and o["pi-extension"]["pi_eof_exit"] == 0
    for scenario in STRUCTURED:
        row = by[("structured", scenario)]
        assert row["host"] == "process" and row["leader_pane"] is False and row["host_closed"], scenario
        assert row["round_trips"] >= 1, scenario
    assert by[("structured", "pi-busy")]["round_trips"] == 2
    assert set(by[("structured", "pi-busy")]["queued"]) == {"leader", "echo"}
    assert by[("structured", "codex-busy-uds")]["busy"] and by[("structured", "codex-busy-uds")]["new_turn"]
    if "--json" in sys.argv:
        print(json.dumps(rows))


if __name__ == "__main__":
    test_e2e_offline_structured_inbox_wakeup()
    if "--json" not in sys.argv:
        print("PASS test_e2e_offline_structured_inbox_wakeup: 6 oracle + 4 structured clean cases")
