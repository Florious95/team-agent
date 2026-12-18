#!/usr/bin/env python3
"""Start the CLI-provided team server immediately, then send once on that connection."""
import json
import os
import subprocess
import sys
import time
import traceback
from pathlib import Path

name = Path(sys.argv[0]).name
if '--version' in sys.argv:
    print('2.1.322 (Claude Code)' if name == 'claude' else 'copilot 1.0.0')
    sys.exit()
if sys.argv[1:3] == ['mcp', 'list']:
    sys.exit()
home = Path.home()
print(('Claude Code' if name == 'claude' else 'Copilot') + '\n> ', end='', flush=True)
if (home / 'armed').exists():
    try:
        while (home / 'defer').exists():
            time.sleep(.02)
        flag = '--mcp-config' if name == 'claude' else '--additional-mcp-config'
        config = Path(sys.argv[sys.argv.index(flag) + 1].removeprefix('@'))
        server = json.loads(config.read_text())['mcpServers']['team_orchestrator']
        env = os.environ.copy()
        if (home / 'stale-claims').exists():
            env.update(TEAM_AGENT_AGENT_ID='other', TEAM_AGENT_OWNER_TEAM_ID='other')
        rpc = subprocess.Popen([server['command'], *server['args']], text=True, env=env,
                               stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        def send(i, method, params):
            print(json.dumps(dict(jsonrpc='2.0', id=i, method=method, params=params)),
                  file=rpc.stdin, flush=True)
        send(1, 'initialize', {'protocolVersion': '2024-11-05'})
        send(2, 'tools/list', {})
        init, catalog = (json.loads(rpc.stdout.readline()) for _ in range(2))
        (home / 'listed').touch()
        while not (home / 'go').exists():
            time.sleep(.02)
        send(3, 'tools/call', {'name': 'send_message', 'arguments': {'to': 'leader', 'content': 'first-reply'}})
        reply = json.loads(rpc.stdout.readline())
        (home / 'result.tmp').write_text(json.dumps([rpc.pid, init, catalog, reply]))
        (home / 'result.tmp').rename(home / 'result')
        rpc.stdin.close()
        rpc.wait(timeout=30)
    except Exception:
        (home / 'failed').write_text(traceback.format_exc())
else:
    (home / 'initial').touch()
os.execv(home / 'team-agent', [name, 'fake-worker', '--workspace', os.getcwd(), '--agent-id', 'worker'])
