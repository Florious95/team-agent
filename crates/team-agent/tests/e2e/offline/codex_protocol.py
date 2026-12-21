"""M39 protocol oracle: the real codex 0.179.0 / Pi 1.8.0 facts the structured channel relies on.

No Team Agent behaviour is exercised here; these cases pin STAGE1_CODEX_PROBE.md §9 so a
client upgrade that changes them fails loudly. `socket-uds` runs under pin-uds.sb (run.py).
"""
import json
from pathlib import Path
import signal
import subprocess
import sys
import threading
import time

import appserver as A
from core import require
from wire import Reply

INBOX_EXTENSION = r'''
import * as fs from "node:fs";
import * as path from "node:path";
export default function (pi: any) {
  const seen = new Set<string>();
  pi.on("session_start", async (_e: any, ctx: any) => {
    const dir = process.env.M39_INBOX as string;
    setInterval(() => {
      let names: string[] = [];
      try { names = fs.readdirSync(dir).sort(); } catch { return; }
      for (const n of names) {
        if (seen.has(n) || !n.endsWith(".txt")) continue;
        seen.add(n);
        const deliverAs = n.startsWith("steer-") ? "steer" : "followUp";
        pi.sendUserMessage(fs.readFileSync(path.join(dir, n), "utf8"), { deliverAs });
      }
    }, 50);
  });
}
'''


def busy(case, c, tid, mock):
    hold = threading.Event()
    mock.rules["BUSY_A"] = A.hold_once("R_BUSY_A", hold)
    n0 = mock.count()
    active = c.request("turn/start", dict(threadId=tid, input=A.text_input("M39:BUSY_A")))["result"]["turn"]["id"]
    case.wait(lambda: mock.count() > n0, "held model request", 15)
    again = c.request("turn/start", dict(threadId=tid, input=A.text_input("M39:BUSY_B")))
    require(again["result"]["turn"]["id"] == active, "busy turn/start must steer the active turn")
    wrong = c.request("turn/steer", dict(threadId=tid, expectedTurnId="00000000-0000-0000-0000-000000000000",
                                         input=A.text_input("M39:STEER_BAD")))
    require("expected active turn id" in wrong.get("error", {}).get("message", ""), "steer precondition")
    hold.set()
    require(c.wait(A.completed(active), 20), "steered turn completes")
    case.report.update(busy_turn_start_steers=True, steer_precondition=True)
    hold2 = threading.Event()
    mock.rules["INT_A"] = A.hold_once("R_INT_A", hold2)
    n0 = mock.count()
    turn = c.request("turn/start", dict(threadId=tid, input=A.text_input("M39:INT_A")))["result"]["turn"]["id"]
    case.wait(lambda: mock.count() > n0, "held interrupt request", 15)
    t0 = time.monotonic()
    c.request("turn/interrupt", dict(threadId=tid, turnId=turn))
    done = c.wait(A.completed(turn), 5)
    hold2.set()
    require(done and done["params"]["turn"]["status"] == "interrupted", "interrupt ends the turn")
    case.report["interrupt_ms"] = round((time.monotonic() - t0) * 1000)


def queue(case, c, tid, mock):
    m = c.mark()
    c.request("thread/queue/add", dict(threadId=tid, clientUserMessageId="q-idle", input=A.text_input("M39:Q_IDLE")))
    require(c.wait(A.user_item("Q_IDLE"), 5, m), "idle queue/add starts a turn")
    require(c.wait(A.completed(), 15, m), "idle queued turn completes")
    hold = threading.Event()
    mock.rules["Q_BUSY"] = A.hold_once("R_Q_BUSY", hold)
    n0 = mock.count()
    m = c.mark()
    active = c.request("turn/start", dict(threadId=tid, input=A.text_input("M39:Q_BUSY")))["result"]["turn"]["id"]
    case.wait(lambda: mock.count() > n0, "held busy request", 15)
    c.request("thread/queue/add", dict(threadId=tid, clientUserMessageId="q-busy", input=A.text_input("M39:Q_FOLLOW")))
    time.sleep(1.0)
    require(not c.wait(A.user_item("Q_FOLLOW"), 0.1, m), "queued input never steers the busy turn")
    hold.set()
    require(c.wait(A.completed(active), 20, m), "busy turn completes")
    follow = c.wait(A.user_item("Q_FOLLOW"), 10, m)
    require(follow and follow["params"]["turnId"] != active, "queued input runs as its own next turn")
    require("thread/queue/changed" in c.methods(m), "queue changes are notified")
    case.report.update(queue_idle_starts=True, queue_busy_follows=True)


def writer(case, c, tid, mock):
    m = c.mark()
    c.request("turn/start", dict(threadId=tid, input=A.text_input("M39:W1")))
    require(c.wait(A.completed(), 20, m), "materialize the rollout first")
    other = A.spawn(case)
    try:
        c2 = A.Client(other)
        A.init(c2, "second-writer")
        error = c2.request("thread/resume", dict(threadId=tid, excludeTurns=True)).get("error", {})
        require("already has an active writer" in error.get("message", ""), "one writer per thread")
        case.report["active_writer"] = error["message"]
    finally:
        other.stdin.close()
        other.wait(15)


def identity(case, c, tid, mock):
    mock.rules["ID_SH"] = A.tool_once("", "exec_command", dict(cmd="env | sort", yield_time_ms=10000), "call_env")
    m = c.mark()
    c.request("turn/start", dict(threadId=tid, input=A.text_input("M39:ID_SH")))
    require(c.wait(A.completed(), 20, m), "shell turn")
    outputs = [x for r in case.wire.records for x in r["body"].get("input", [])
               if x.get("type") == "function_call_output" and x.get("call_id") == "call_env"]
    text = json.dumps(outputs)
    require(f"CODEX_THREAD_ID={tid}" in text and "CODEX_HOME=" in text, "native shell carries the thread id")
    mock.rules["ID_MCP"] = A.tool_once("mcp__fixture", "ping", {}, "call_ping")
    m = c.mark()
    c.request("turn/start", dict(threadId=tid, input=A.text_input("M39:ID_MCP")))
    require(c.wait(A.completed(), 20, m), "MCP turn")
    calls = [json.loads(l) for l in (case.root / "mcp.log").read_text().splitlines()]
    require(calls and calls[-1]["_meta"]["threadId"] == tid, "tools/call _meta.threadId names the thread")
    case.report.update(shell_thread_id=True, mcp_meta_thread_id=True)


def socket_uds(case, mock):
    sock = case.root / "t" / "a.sock"
    server = subprocess.Popen(["codex", "app-server", "--listen", f"unix://{sock}"], env=case.env, cwd=case.work,
                              stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        case.wait(sock.exists, "listening socket", 15)
        require(oct(sock.stat().st_mode & 0o777) == "0o600", "private socket")
        gui = A.uds_client(sock)
        A.init(gui, "gui")
        tid = A.start_thread(gui, case)
        ta = A.uds_client(sock)
        A.init(ta, "team-agent")
        g, t = gui.mark(), ta.mark()
        turn = ta.request("turn/start", dict(threadId=tid, input=A.text_input("M39:TA_INJECT")))["result"]["turn"]["id"]
        require(gui.wait(A.completed(turn), 20, g), "the subscribed GUI sees an injected turn")
        time.sleep(0.3)
        require(set(ta.methods(t)) <= {"thread/status/changed", "thread/readState/changed"},
                "an unsubscribed client sees no item events")
        g = gui.mark()
        out = subprocess.run(["codex", "queue", "--remote", f"unix://{sock}", "--thread", tid, "--message", "M39:EXT_Q"],
                             env=case.env, cwd=case.work, capture_output=True, text=True, timeout=30)
        require(out.returncode == 0, "codex queue --remote")
        t0 = time.monotonic()
        require(gui.wait(A.user_item("EXT_Q"), 5, g), "codex queue --remote is picked up")
        case.report["remote_queue_ms"] = round((time.monotonic() - t0) * 1000)
        server.stdin.close()
        time.sleep(1.0)
        require(server.poll() is None, "socket mode ignores stdin EOF")
        server.send_signal(signal.SIGTERM)
        require(server.wait(15) == 0 and not sock.exists(), "SIGTERM exits 0 and removes the socket")
        case.report.update(subscribers_only=True, stdin_eof_ignored=True)
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()


def pi_extension(case):
    agent = case.root / "pi"
    case.env.update(PI_CODING_AGENT_DIR=str(agent), PI_OFFLINE="1", M39_INBOX=str(case.work / "inbox"))
    (case.work / "inbox").mkdir()
    (case.root / "mcpfix.py").write_text(A.MCP_FIXTURE)
    (agent / "models.json").write_text(json.dumps({"providers": {"m39": {"baseUrl": case.base + "/v1",
        "api": "openai-completions", "apiKey": "m35-fixture-only",
        "models": [{"id": "m39-chat", "name": "M39", "contextWindow": 128000, "maxTokens": 4096}]}}}))
    (agent / "settings.json").write_text(json.dumps({"defaultProvider": "m39", "defaultModel": "m39-chat",
                                                     "defaultThinkingLevel": "off", "quietStartup": True}))
    (agent / "mcp.json").write_text(json.dumps({"mcpServers": {"fixture": {"command": sys.executable,
        "args": ["-I", str(case.root / "mcpfix.py")], "env": {"M39_MCP_LOG": str(case.root / "mcp.log")},
        "exposure": "direct"}}}))
    (agent / "extensions").mkdir()
    (agent / "extensions" / "m39-inbox.ts").write_text(INBOX_EXTENSION)  # the user's explicit opt-in
    hold = threading.Event()
    seen = []

    def script(request):
        msgs = request["body"].get("messages", [])
        users = [m["content"] if isinstance(m["content"], str) else "".join(p.get("text", "") for p in m["content"])
                 for m in msgs if m.get("role") == "user"]
        seen.append(dict(users=users, tools=[t["function"]["name"] for t in request["body"].get("tools", [])]))
        if users and "P_BUSY" in users[-1] and not hold.is_set():
            return Reply(text="R_BUSY", hold=hold)
        return Reply(text="R_OK")
    case.wire.script = script
    pi = subprocess.Popen(["pi", "--mode", "rpc"], env=case.env, cwd=case.work, text=True, bufsize=1,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    events = []
    threading.Thread(target=lambda: [events.append(json.loads(l)) for l in pi.stdout if l.strip()], daemon=True).start()
    try:
        pi.stdin.write(json.dumps({"id": "s", "type": "get_state"}) + "\n")
        pi.stdin.flush()
        case.wait(lambda: any(e.get("id") == "s" for e in events), "pi get_state", 20)
        (case.work / "inbox" / "follow-1.txt").write_text("M39:P_IDLE")
        case.wait(lambda: any(e.get("type") == "agent_settled" for e in events), "idle followUp starts a turn", 15)
        require(any("P_IDLE" in json.dumps(e) and e.get("type") == "message_end" for e in events), "GUI sees it")
        require("mcp__fixture__ping" in seen[0]["tools"], "\"exposure\":\"direct\" declares the MCP tool")
        pi.stdin.write(json.dumps({"id": "p", "type": "prompt", "message": "M39:P_BUSY"}) + "\n")
        pi.stdin.flush()
        case.wait(lambda: any(s["users"] and "P_BUSY" in s["users"][-1] for s in seen), "held Pi request", 15)
        (case.work / "inbox" / "follow-2.txt").write_text("M39:P_FOLLOW")
        time.sleep(0.3)
        (case.work / "inbox" / "steer-3.txt").write_text("M39:P_STEER")
        time.sleep(0.5)
        hold.set()
        case.wait(lambda: sum(e.get("type") == "agent_settled" for e in events) >= 2, "busy settled", 20)
        order = [u[-1] for u in (s["users"] for s in seen) if u][-3:]
        require(order[-2:] == ["M39:P_STEER", "M39:P_FOLLOW"], "steer precedes follow-up: " + json.dumps(order))
        case.report.update(pi_idle_follow_starts=True, pi_steer_before_follow=True, pi_direct_exposure=True)
    finally:
        pi.stdin.close()
        case.report["pi_eof_exit"] = pi.wait(15)


def run(case):
    A.configure(case)
    if case.scenario == "pi-extension":
        return pi_extension(case)
    mock = A.Mock(case)
    if case.scenario == "socket-uds":
        return socket_uds(case, mock)
    server = A.spawn(case)
    try:
        c = A.Client(server)
        A.init(c)
        tid = A.start_thread(c, case)
        {"busy": busy, "queue": queue, "writer": writer, "identity": identity}[case.scenario](case, c, tid, mock)
        case.report["thread"] = tid
    finally:
        server.stdin.close()
        case.report["stdio_eof_exit"] = server.wait(15)
