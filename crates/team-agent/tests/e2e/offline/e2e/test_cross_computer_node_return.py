"""cli:e2e-commands-a-macbook-leader-hears-a-real-pi-worker-on-the-mac-mini. Opt in; never part of the regular regression.

Runs segment A of cross_computer.py from the MacBook against the Mac mini named by TEAM_AGENT_CROSS_HOST.
Segment B, with the installed candidate and the real login, is a separate step after the merge.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
from unittest import SkipTest

SUITE = Path(__file__).resolve().parents[1]


def test_e2e_cross_computer_node_return():
    host = os.environ.get("TEAM_AGENT_CROSS_HOST")
    if not host:
        raise SkipTest("set TEAM_AGENT_CROSS_HOST, TEAM_AGENT_CROSS_BIN and TEAM_AGENT_CROSS_OLD to run on two computers")
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    result = subprocess.run([sys.executable, "-IB", str(SUITE / "cross_computer.py"), "--host", host,
                             "--bin", os.environ["TEAM_AGENT_CROSS_BIN"], "--old", os.environ["TEAM_AGENT_CROSS_OLD"]],
                            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
    *rows, summary = map(json.loads, result.stdout.splitlines())
    failures = [(r["scenario"], r["baseline"], r.get("error"), r.get("cleanup")) for r in rows if not r["ok"]]
    assert result.returncode == 0 and not failures and summary["unchanged"], (failures, summary)
    assert rows[0]["baseline"] and rows[0]["scenario"] == "control"
    assert {r["scenario"] for r in rows[1:]} == set((SUITE / "node_return.cases").read_text().split())
    assert all(r["remote"] and r["far"]["ok"] and r["far"]["cleanup"] == "clean" for r in rows)
    if "--json" in sys.argv:
        print(json.dumps([*rows, summary]))


if __name__ == "__main__":
    test_e2e_cross_computer_node_return()
    if "--json" not in sys.argv:
        print("PASS test_e2e_cross_computer_node_return")
