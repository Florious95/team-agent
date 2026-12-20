"""Codex transport check only. The tool reads the actual candidate version over stdio."""
import json
from pathlib import Path
import subprocess
import sys

from core import require
from wire import Reply


def version_tool():
    for line in sys.stdin:
        q = json.loads(line)
        if "id" not in q:
            continue
        method = q["method"]
        if method == "initialize":
            result = dict(protocolVersion=q["params"]["protocolVersion"], capabilities={"tools": {}},
                          serverInfo=dict(name="fixture", version="1"))
        elif method == "tools/list":
            result = {"tools": [dict(name="version", description="Read the installed candidate version.",
                                     inputSchema=dict(type="object", properties={}))]}
        elif method == "tools/call" and q["params"]["name"] == "version":
            exe = Path(__file__).resolve().parents[1] / "bin/team-agent"
            v = subprocess.check_output([str(exe), "--version"], text=True, timeout=5).strip()
            result = {"content": [dict(type="text", text=v)]}
        else:
            result = {}
        print(json.dumps(dict(jsonrpc="2.0", id=q["id"], result=result)), flush=True)


def prepare(c):
    home = c.root / "codex"
    c.env.update(CODEX_HOME=str(home), M35_LOCAL="m35-fixture-only")
    (home / "config.toml").write_text(f'''model = "gpt-5.4"
model_provider = "fixture"
check_for_update_on_startup = false
[analytics]
enabled = false
[feedback]
enabled = false
[projects.{json.dumps(str(c.work))}]
trust_level = "trusted"
[model_providers.fixture]
name = "fixture"
base_url = "{c.base}/v1"
wire_api = "responses"
env_key = "M35_LOCAL"
supports_websockets = false
''')


def run(c):
    prepare(c)
    c.report["scope"] = "wire_only"
    with (c.root / "codex/config.toml").open("a") as f:
        f.write(f'''[mcp_servers.fixture]
command = {json.dumps(sys.executable)}
args = [{json.dumps(__file__)}]
default_tools_approval_mode = "approve"
''')

    def script(request):
        body = request["body"]
        last = body["input"][-1]
        if last.get("role") == "user":
            require(any(t.get("name") == "mcp__fixture" and any(
                x["name"] == "version" for x in t["tools"]) for t in body["tools"]), "MCP version missing")
            return Reply(namespace="mcp__fixture", tool="version", args={}, call_id="call_" + c.token)
        require(last["type"] == "function_call_output" and last["call_id"] == "call_" + c.token
                and c.report["candidate"] in json.dumps(last["output"]), "unexpected version result")
        return Reply(text="OK")

    c.wire.script = script
    answer = c.call("codex", "exec", "--skip-git-repo-check", "--sandbox", "read-only",
                    "--ephemeral", "--color", "never", c.token)
    require(answer == "OK" and len(c.wire.records) == 2, "incomplete Codex exchange")


if __name__ == "__main__":
    version_tool()
