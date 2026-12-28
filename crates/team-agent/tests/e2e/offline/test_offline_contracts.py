"""Opt-in guards: one fresh subprocess campaign shared only within this test process."""
import json
import os
from functools import lru_cache
from pathlib import Path
import subprocess
import sys
import tempfile
from types import SimpleNamespace
from unittest import SkipTest

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str(ROOT))
from core import checked_base, require
from protocols import encode
from run import ROUND, lanes, run
from wire import Reply


def _opt_in():
    if not os.environ.get("TEAM_AGENT_OFFLINE_BIN"):
        raise SkipTest("set TEAM_AGENT_OFFLINE_BIN on the isolated macOS host")


@lru_cache(maxsize=1)
def _cases():
    _opt_in()
    # The scenario checks actual simultaneous live roots before returning any rows.
    script = ROOT / "e2e/test_offline_real_cli_e2e.py"
    rows = json.loads(subprocess.check_output([sys.executable, "-IB", str(script), "--json"]))
    return {(r["lane"], r["scenario"]): r for r in rows}


def test_lanes_are_discovered_from_the_folder():
    assert set(ROUND) == {"pi", "claude", "codex"}
    assert {*ROUND, "pi_rpc", "nested_rpc", "pi_frame", "claude_startup", "claude_resume", "codex_protocol",
            "structured", "renewal"} <= set(lanes())
    assert not {"run", "core", "wire", "protocols", "appserver", "test_offline_contracts"} & set(lanes())
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "extra.py"
        # Reading a lane must not execute it on the host.
        path.write_text('raise RuntimeError("imported")\nDIRS = ("extra-home",)\ndef run(case): pass\n')
        assert lanes(Path(folder)) == {"extra": ("extra-home",)}
        for escape in ("../out", "/tmp", "a/b", ".."):
            path.write_text(f"DIRS = ({escape!r},)\ndef run(case): pass\n")
            try:
                lanes(Path(folder))
            except ValueError:
                continue
            raise AssertionError("escaping lane directory accepted")
    refused = subprocess.run([sys.executable, "-IB", str(ROOT / "run.py"), "--provider", "no_such_lane"],
                             capture_output=True, text=True)
    assert refused.returncode == 2 and "invalid choice" in refused.stderr


def test_loopback_only_or_stop():
    _opt_in()
    args = SimpleNamespace(scratch="/private/tmp", tools=None, bin=None, prefix=[], timeout=15)
    row = run("egress", "smoke", args)
    require(row["ok"] and row["cleanup"] == "clean" and row["requests"] == 0, "egress gate failed")
    proof = row["egress"]
    assert proof["loopback"] == 204 and proof["ps"] and proof["negative_ms"] < 1000
    assert all(proof[k] == "EPERM" for k in ("bind", "other_port", "tcp", "udp"))
    assert proof["dns"] == "EAI_NONAME" and proof["invalid_origins_rejected"] == 4
    for value in (None, "", "https://example.com", "http://127.0.0.1:8001"):
        try:
            checked_base(value, 8000)
        except ValueError:
            continue
        raise AssertionError("invalid model origin accepted")


def test_wire_requests_drive_tool_replay():
    cases = _cases()
    for (lane, scenario), row in cases.items():
        assert row["requests"] >= 2 and row["start"]["ok"]
        assert row["developer_role" if lane == "codex" else "worker_role_and_mcp"]
        for i in range(1, 3 if scenario in ("busy", "restart", "fork") else 2):
            send = row[f"send{i}"]
            assert send["stored"] and send["live"] and send["delivery"] == "physical"
            assert (f"reply{i}" if lane == "codex" else f"result:reply{i}") in row["steps"]
            assert (row["mcp_reply"] if lane == "claude" else row[f"reply{i}"]["delivery"]) == "physical"
    # Also check the shared SSE serializer's correlation with a real delivery ID.
    row = cases["codex", "cold-0"]
    call = row["reply1"]["message_id"]
    payload = encode({"path": "/v1/responses", "body": {"model": "gpt-5.5", "stream": True}},
                     Reply(namespace="mcp__team_orchestrator", tool="send_message", args={}, call_id=call))
    events = [json.loads(line[6:]) for line in payload.splitlines() if line.startswith(b"data: ")]
    assert events[1]["item"]["call_id"] == call and events[1]["item"] == events[-1]["response"]["output"][0]


def test_startup_and_busy_input_races():
    cases = _cases()
    for target in (0, 100, 500):
        cold = f"cold-{target}"
        pi = cases["pi", cold]["start_to_send_ms"]
        claude = cases["claude", cold]["startup"]
        codex = cases["codex", cold]["first_send_ms"]
        assert target <= pi < target + 25 and claude["target_ms"] == target
        assert all(target <= ms < target + 50 for ms in (claude["actual_ms"], codex))
    assert all(0 <= ms < 100 for ms in (cases["pi", "instant"]["first_tool_ms"],
                                       cases["claude", "cold-0"]["first_sse_ms"],
                                       cases["codex", "cold-0"]["latency_ms1"]))
    pi = cases["pi", "busy"]["busy_ms"]
    assert pi["send2_tool"] < pi["send2_receipt"] <= pi["release"] < pi["queued_input"]
    claude = cases["claude", "busy"]
    assert claude["queue"] == "absorbed_mid_turn" and claude["turns_verified"] == 2
    codex = cases["codex", "busy"]
    assert codex["busy_input_seen"] and codex["held_ns"] <= codex["send2_approved_ns"] < (
        codex["released_ns"]) < codex["second_request_ns"]


def test_parallel_runs_require_full_coverage():
    cases = _cases()
    common = {"cold-0", "cold-100", "cold-500", "busy", "restart"}
    extra = {"pi": {"instant", "stop", "leader", "fork"}, "claude": set(), "codex": {"leader"}}
    require(set(cases) == {(p, s) for p in extra for s in common | extra[p]}, "incomplete lane coverage")
    assert len({r["binary_sha256"] for r in cases.values()}) == 1
    for r in cases.values():
        assert r["ok"] and r["stop"]["ok"] and r["cleanup"] == "clean"
    pi = cases["pi", "restart"]["native_uuids"]
    assert len(pi) == 2 and pi[0] == pi[1] and cases["pi", "stop"]["exit"]["tmux_listeners"] == 0
    fork, twin = cases["pi", "fork"]["fork"], cases["pi", "fork"]["native_uuids"]
    assert fork["status"] == "forked" and fork["release_waiters"] == 0 and len(set(twin)) == 2
    claude = cases["claude", "restart"]
    assert claude["restart"]["mode"] == "resumed" and claude["start"]["pid"] != claude["restart"]["pid"]
    codex = cases["codex", "restart"]
    assert codex["resumed_history"] and codex["sessions"][0] == codex["sessions"][1]
    assert cases["codex", "leader"]["managed_leader"] and cases["pi", "leader"]["empty_workspace"]

    rpc = ROOT / "e2e/test_offline_pi_rpc.py"
    rows = json.loads(subprocess.check_output([sys.executable, "-IB", str(rpc), "--json"]))
    assert rows and all(r["binary_sha256"] == cases["pi", "leader"]["binary_sha256"] for r in rows)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    for test in (test_lanes_are_discovered_from_the_folder, test_loopback_only_or_stop, test_wire_requests_drive_tool_replay,
                 test_startup_and_busy_input_races, test_parallel_runs_require_full_coverage):
        test()
        print("PASS", test.__name__, flush=True)
