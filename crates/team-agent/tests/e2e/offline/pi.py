"""Real Pi leader, worker, MCP reply, leader consumption and native stop."""
import json
import threading
import time

from core import require
from wire import Reply


def prepare(c):
    agent = c.root / "pi"
    c.env.update(PI_CODING_AGENT_DIR=str(agent), PI_OFFLINE="1")
    model = dict(id="m35-chat", name="M35", contextWindow=128000, maxTokens=4096)
    provider = dict(baseUrl=c.base + "/v1", api="openai-completions",
                    apiKey="m35-fixture-only", models=[model])
    (agent / "models.json").write_text(json.dumps({"providers": {"m35": provider}}))
    (agent / "settings.json").write_text(json.dumps(dict(
        defaultProvider="m35", defaultModel="m35-chat", defaultThinkingLevel="off", quietStartup=True)))


def run(c):
    prepare(c)
    role, task, answer, boot = [tag + c.token for tag in ("ROLE", "TASK", "ANSWER", "BOOT")]
    replied = threading.Event()
    seen = []
    c.report["scope"] = "team_smoke"

    def once(step):
        require(step not in seen, "duplicate " + step)
        seen.append(step)
        c.report["steps"] = seen

    def receipt(step):
        data = json.loads((c.work / (step + ".json")).read_text())
        c.report[step] = {k: data[k] for k in ("ok", "status", "live", "delivery", "stored") if k in data}
        require(data["ok"], "failed " + step)
        if step == "stop":
            stop, = data["steps"]
            fields = ("ok", "status", "probe_degraded", "verification_degraded", "session_closed")
            c.report["verified_stop"] = {k: stop[k] for k in fields}
            require(stop["ok"] and stop["session_closed"] and not stop["probe_degraded"]
                    and not stop["verification_degraded"] and stop["residuals"] == {
                        "owned_files": [], "processes": [], "sessions": []}, "unverified or partial stop")
            c.report["residuals"] = stop["residuals"]
        return data

    def script(request):
        b = request["body"]
        last = b["messages"][-1]
        content = json.dumps(last.get("content"))
        calls = {t["function"]["name"] for t in b["tools"]}

        def shell(step, command):
            require("bash" in calls, "leader shell unavailable")
            cmd = "team-agent " + command + " --team current --json > " + step + ".json"
            return Reply(tool="bash", args={"command": cmd}, call_id=step)

        if last["role"] == "tool":
            step = last["tool_call_id"]
            once("result:" + step)
            if step == "reply":
                result = json.loads(last["content"])
                require(result["ok"] and result["recipient"] == "leader" and result["live"]
                        and result["delivery"] == "physical" and not result["duplicate"], "MCP reply failed")
                c.report["mcp_reply"] = result["delivery"]
                replied.set()
                return Reply(text="REPLIED")
            data = receipt(step)
            if step == "start":
                return shell("send", "send --detail echo " + task)
            if step == "send":
                require(data.get("stored") and data.get("live") and data.get("delivery") == "physical",
                        "not physically delivered")
                return Reply(text="SENT")
            require(step == "stop", "unexpected tool")
            return Reply(text="STOPPED")

        require(last["role"] == "user", "unexpected Pi message")
        if boot in content:
            once("launch")
            return shell("start", "start echo --provider pi --model m35/m35-chat --bypass false --role " + role)
        if task in content:
            once("worker")
            require(any(m["role"] == "system" and role in json.dumps(m["content"])
                        for m in b["messages"]), "worker role not in system")
            require("from leader" in content and not any(
                m["role"] == "user" and role in json.dumps(m["content"]) for m in b["messages"]),
                "worker user message polluted")
            names = [x for x in calls if x.endswith("__send_message")]
            require(len(names) == 1 and all(any(x.endswith("__" + tool) for x in calls)
                                          for tool in ("report_result", "get_team_status")),
                    "missing or ambiguous Team MCP tools")
            c.report["worker_role_and_mcp"] = True
            return Reply(tool=names[0], args={"to": "leader", "content": answer}, call_id="reply")
        require(answer in content and "from echo" in content, "unexpected leader turn")
        once("leader_received")
        stop = shell("stop", "stop")
        stop.hold = replied
        return stop

    c.wire.script = script
    c.tmux("new-session", "-d", "-x", "154", "-y", "42", "-s", "leader",
           "team-agent", "pi", "--", "--model", "m35/m35-chat")

    def frame():
        return c.tmux("capture-pane", "-p", "-t", "leader", check=False)

    c.wait(lambda: "• leader" in frame(), "Pi leader prompt", 10)
    c.tmux("send-keys", "-t", "leader", "-l", boot)
    time.sleep(0.25)  # Separate the leader's pasted boot text from Enter; never wait after worker start.
    c.tmux("send-keys", "-t", "leader", "Enter")
    c.wait(lambda: c.wire.records, "leader first POST", 6)
    c.wait(lambda: "STOPPED" in frame(), "leader final text", 18)
    inbox = json.loads(c.call("team-agent", "inbox", "leader", "-n", "2", "--team", "current", "--json"))
    require([(m["sender"], m["recipient"], m["content"]) for m in inbox["messages"]]
            == [("echo", "leader", answer)], "not exactly one reply")
    require(set(seen) == {"launch", "result:start", "result:send", "worker", "result:reply",
                          "leader_received", "result:stop"}, "missing round trip")
