"""Opt-in macOS scenario. Set TEAM_AGENT_OFFLINE_BIN and TEAM_AGENT_OFFLINE_TOOLS."""
import hashlib
import json
import os
from functools import lru_cache
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from unittest import SkipTest


SUITE = Path(__file__).resolve().parents[1]
CONFIGS = {"pi": "pi/models.json", "claude": "h/.claude/settings.json", "codex": "codex/config.toml"}


@lru_cache(maxsize=1)
def _parallel():
    if not os.environ.get("TEAM_AGENT_OFFLINE_BIN"):
        raise SkipTest("opt in with TEAM_AGENT_OFFLINE_BIN on the isolated macOS host")
    binary = Path(os.environ["TEAM_AGENT_OFFLINE_BIN"]).resolve(strict=True)
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="offline-") as scratch:
        command = [sys.executable, "-IB", str(SUITE / "run.py"), "--provider", "all",
                   "--bin", str(binary), "--tools", os.environ["TEAM_AGENT_OFFLINE_TOOLS"],
                   "--scratch", scratch]
        # The runner emits JSON only after every lane finishes. Observe simultaneous
        # live fixture trees, not merely the presence of three eventual summaries.
        overlap = False
        with tempfile.TemporaryFile() as output:
            with subprocess.Popen(command, stdout=output, env={"HOME": scratch, "PATH": "/usr/bin:/bin"}) as p:
                while p.poll() is None:
                    if not overlap:
                        active = {lane: d for d in Path(scratch).glob("m35-*")
                                  if (d / "cli").is_socket() and not (d / "result.json").exists()
                                  for lane, config in CONFIGS.items() if (d / config).is_file()}
                        overlap = len(set(active.values())) == 3
                    time.sleep(0.05)
            output.seek(0)
            rows = [json.loads(line) for line in output]
        assert not any(Path(scratch).iterdir()), "fixture residue"
        assert p.returncode == 0, [(r["lane"], r["scenario"], r.get("error")) for r in rows if not r["ok"]]
    assert overlap, "never observed three independent active provider panes"
    assert rows and all(r["binary_sha256"] == digest for r in rows)
    return rows


def test_e2e_offline_real_cli_core_flows():
    rows = _parallel()
    cases = {(r["lane"], r["scenario"]): r for r in rows}
    common = {"cold-0", "cold-100", "cold-500", "busy", "restart"}
    extra = {"pi": {"leader", "instant", "stop", "fork"}, "claude": set(), "codex": {"leader"}}
    assert len(cases) == len(rows) and set(cases) == {
        (lane, case) for lane in CONFIGS for case in common | extra[lane]}
    for (lane, case), r in cases.items():
        assert r["ok"] and r["start"]["ok"] and r["requests"] > 0
        assert r["developer_role" if lane == "codex" else "worker_role_and_mcp"]
        assert r["egress"]["loopback"] == 204 and r["egress"]["tcp"] == "EPERM"
        count = 2 if case in ("restart", "busy", "fork") else 1
        for i in range(1, count + 1):
            assert r[f"send{i}"]["delivery"] == "physical"
            delivery = r["mcp_reply"] if lane == "claude" else r[f"reply{i}"]["delivery"]
            assert delivery == "physical"
            assert ("received" if lane == "claude" else "leader") + str(i) in r["steps"]
        assert r["stop"]["ok"] and r["cleanup"] == "clean"
        assert r.get("residuals", r["stop"].get("residuals")) == {
            "owned_files": [], "processes": [], "sessions": []}
        if case == "restart":
            assert r["restart"]["ok"]
        if case.startswith("cold-"):
            actual = (r["start_to_send_ms"] if lane == "pi" else
                      r["first_send_ms"] if lane == "codex" else r["startup"]["actual_ms"])
            assert 0 <= actual - int(case.split("-")[1]) < 50
    assert cases["pi", "instant"]["first_tool_ms"] < 100
    assert cases["claude", "cold-0"]["first_sse_ms"] < 100
    assert cases["codex", "cold-0"]["latency_ms1"] < 100
    assert cases["pi", "busy"]["busy_overlap"]
    assert cases["claude", "busy"]["queue"] == "absorbed_mid_turn"
    assert cases["codex", "busy"]["busy_input_seen"]
    assert cases["pi", "leader"]["empty_workspace"]
    fork = cases["pi", "fork"]["fork"]
    assert fork["ok"] and fork["status"] == "forked" and fork["backing_state"] == "verified"
    assert fork["release_waiters"] == 0 and fork["source_unchanged"] and cases["pi", "fork"]["inherited_messages"] >= 4
    assert len(set(cases["pi", "fork"]["native_uuids"])) == 2 and not cases["pi", "fork"]["exit"]["worker_alive"]
    assert cases["claude", "cold-0"]["isolated_config"]
    assert cases["codex", "leader"]["managed_leader"]


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    test_e2e_offline_real_cli_core_flows()
    if "--json" in sys.argv:
        print(json.dumps(_parallel()))
    else:
        print("PASS test_e2e_offline_real_cli_core_flows: 22/22 flows, 20 clean cases, parallel overlap")
