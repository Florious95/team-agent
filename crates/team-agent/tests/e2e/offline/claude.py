"""Claude Code transport check only, not a Team Agent lifecycle result."""
import json

from core import require
from wire import Reply


def prepare(c):
    config = c.root / "claude"
    extra = dict(CLAUDE_CODE_TMPDIR=c.env["TMPDIR"], CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1")
    c.env.update(extra, CLAUDE_CONFIG_DIR=str(config), ANTHROPIC_BASE_URL=c.base,
                 ANTHROPIC_AUTH_TOKEN="m35-fixture-only", DISABLE_AUTOUPDATER="1",
                 DISABLE_TELEMETRY="1", DISABLE_ERROR_REPORTING="1")
    (config / ".claude.json").write_text(json.dumps(dict(
        hasCompletedOnboarding=True, projects={str(c.work): {"hasTrustDialogAccepted": True}})))
    (config / "settings.json").write_text(json.dumps(dict(env=extra, permissions={"allow": ["Bash(echo:*)"]})))


def run(c):
    prepare(c)
    c.report["scope"] = "wire_only"
    marker = "echo_" + c.token

    def script(request):
        messages = request["body"]["messages"]
        last = messages[-1]["content"]
        if len(messages) == 1:
            require(any(t["name"] == "Bash" for t in request["body"]["tools"]), "Bash missing")
            return Reply(tool="Bash", args={"command": "echo " + marker}, call_id="toolu_" + c.token)
        result = last[0]
        require(result["type"] == "tool_result" and result["tool_use_id"] == "toolu_" + c.token
                and not result["is_error"] and marker in result["content"], "unexpected Bash result")
        return Reply(text="OK", delay_ms=10)

    c.wire.script = script
    answer = c.call("claude", "--print", "--no-session-persistence", "--system-prompt", "Test.",
                    "--model", "claude-sonnet-4-6", "--tools", "Bash", "--allowedTools",
                    "Bash(echo:*)", "--strict-mcp-config", c.token)
    require(answer == "OK" and len(c.wire.records) == 2, "incomplete Claude exchange")
