"""python3 test_early_mcp.py /path/to/team-agent [published|fresh|roster|reuse|add|restart|rebuild|copilot]

Real CLI, tmux and stdio server. The provider stand-in opens the supplied MCP
configuration on entry, not when the leader finishes starting the seat.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

from test_initial_terminal_live import check, wait


START = 'team-agent start worker --provider claude --model claude-haiku-5-5 --team crew --json'
INITIAL = START + '; while [ ! -e "$HOME/initial" ]; do sleep .02; done'
CASES = {
    'published': ('touch "$HOME/defer"', START),
    'fresh': (':', START),
    'roster': (':', 'team-agent start --from roles --workspace . --team crew --json'),
    'reuse': ('team-agent start retired --provider fake --model fake --team old --json && '
              'team-agent stop --team old --json', START),
    'copilot': (':', 'team-agent start worker --provider copilot --model gpt-5.5 --team crew --json'),
    'add': ('team-agent start anchor --provider fake --model fake --team crew --json', START),
    'restart': (INITIAL, 'team-agent restart worker --team crew --json'),
    'rebuild': (INITIAL, 'team-agent team restart --team crew --json'),
}


def test_early_mcp(root, binary, case):
    home, work, tmp = root / 'home', root / 'work', root / 'tmp'
    for path in (home, work, tmp):
        path.mkdir(mode=0o700)
    if case == 'roster':
        roles = work / 'roles'
        (roles / 'agents').mkdir(parents=True)
        (roles / 'TEAM.md').write_text('---\nname: crew\nprovider: claude\n---\nTeam.\n')
        (roles / 'agents/worker.md').write_text(
            '---\nname: worker\nprovider: claude\nmodel: claude-haiku-5-5\ntools: [mcp_team]\n---\nReply.\n')
    tmux = Path(shutil.which('tmux')).resolve()
    (home / 'real-tmux').symlink_to(tmux)
    (home / 'team-agent').symlink_to(binary)
    fixtures = Path(__file__).resolve().parents[2] / 'fixtures/early_mcp'
    for name in ('tmux', 'claude', 'copilot'):
        shutil.copyfile(fixtures / ('tmux.sh' if name == 'tmux' else 'provider.py'), home / name)
        (home / name).chmod(0o700)
    env = dict(PATH=f'{home}:{os.environ["PATH"]}', HOME=str(home), USER=os.environ['USER'],
               TMPDIR=str(tmp), TMUX_TMPDIR=str(tmp), XDG_CONFIG_HOME=str(home / 'config'),
               LANG='en_US.UTF-8', SHELL='/bin/sh', TERM='xterm-256color')

    def call(*args, required=True):
        return subprocess.run(args, cwd=work, env=env, capture_output=True, text=True,
                              check=required, timeout=30).stdout.strip()

    repo = Path(__file__).resolve().parents[5]
    package = json.loads((repo / 'package.json').read_text())
    version = package['version']
    for dependency, pin in package['optionalDependencies'].items():
        platform = repo / 'npm/platform-packages' / dependency.split('/')[-1] / 'package.json'
        manifest = json.loads(platform.read_text())
        check(manifest['name'] == dependency and manifest['version'] == pin == version,
              f'platform mismatch: {dependency}')
    check(call(binary, '--version') == f'team-agent {version}', 'binary/package mismatch')
    socket = root / 'leader.sock'
    leader = [tmux, '-S', socket]
    setup, operation = CASES[case]
    script = f'''set -e
trap 'echo "launch failed" > "$HOME/failed"; exec cat' EXIT
{setup}
touch "$HOME/armed"
{operation}
stty -echo
rm -f "$HOME/defer"
touch "$HOME/ready"
trap - EXIT
exec cat'''

    def screen():
        return call(*leader, 'capture-pane', '-p', '-S', '-100').splitlines()

    def done(name):
        if (home / 'failed').exists():
            raise RuntimeError((home / 'failed').read_text() + '\n' + '\n'.join(screen()))
        return (home / name).exists()

    try:
        call(*leader, '-f', '/dev/null', 'new-session', '-d', '-x', '240', '-y', '60',
             '/bin/sh', '-c', script)
        wait(lambda: done('ready') and done('listed'), 'missing worker handshake')
        check(done('held') == (case != 'published'), 'spawn acknowledgement was not controlled')
        teams = json.loads((work / '.team/runtime/state.json').read_text())['teams']
        seat = teams['crew']['agents']['worker']
        if case == 'reuse':
            old = teams['old']['agents']['retired']
            check(teams['old']['status'] == 'shutdown' and old['status'] == 'stopped'
                  and teams['old']['tmux_socket'] == teams['crew']['tmux_socket']
                  and old['pane_id'] == seat['pane_id'] and old['pane_pid'] != seat['pane_pid'],
                  'the old pane number was not reused')
        check(seat['status'] == 'running' and seat['pane_pid'], 'no published worker')
        (home / 'go').touch()
        pid, init, catalog, frame = wait(lambda: done('result') and json.loads((home / 'result').read_text()),
                                        'missing first reply')
        check([init['id'], catalog['id'], frame['id']] == [1, 2, 3], 'wrong response order')
        check(init['result']['serverInfo']['version'] == version, 'MCP version mismatch')
        check(any(t['name'] == 'send_message' for t in catalog['result']['tools']), 'no send tool')
        result = frame['result']
        receipt = json.loads(result['content'][0]['text'])
        order = 'listed before publication' if done('early') else 'spawn returned before list'
        print(case, version, order, 'server', pid, 'pane', seat['pane_id'], flush=True)
        check(not result['isError'] and receipt['status'] == 'sent', json.dumps(receipt))
        events = map(json.loads, (work / '.team/logs/events.jsonl').read_text().splitlines())
        lists = [e for e in events if e['event'] == 'mcp.tools_list_response_written' and e['pid'] == pid]
        check(len(lists) == 1 and lists[0]['initialize_response_flushed']
              and lists[0]['agent_id'] == 'worker' and lists[0]['owner_team_id'] == 'crew', lists)
        inbox = json.loads(call(binary, 'inbox', 'leader', '--team', 'crew', '--json'))
        rows = [m for m in inbox['messages'] if m['content'] == 'first-reply']
        check(len(rows) == 1 and rows[0]['sender'] == 'worker' and rows[0]['team'] == 'crew'
              and rows[0]['message_id'] == receipt['message_id'], f'wrong delivery: {rows}')
        if case == 'reuse':
            other = json.loads(call(binary, 'inbox', 'leader', '--team', 'old', '--json'))
            check(not other['messages'], 'cross-team delivery')
        wait(lambda: 'first-reply' in screen(), 'leader did not receive first reply')
        lines = screen()
        check(lines.count('Team Agent message from worker:') == lines.count('first-reply') == 1,
              'leader did not see exactly one reply')
    finally:
        for path in [socket, *tmp.glob('tmux-*/ta-*')]:
            if path.is_socket() and path.resolve().is_relative_to(root):
                call(tmux, '-S', path, 'kill-server', required=False)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('case', nargs='?', choices=CASES)
    args = parser.parse_args()
    for name in ([args.case] if args.case else CASES):
        with tempfile.TemporaryDirectory(prefix='ta-first-', dir='/tmp') as private:
            test_early_mcp(Path(private).resolve(), args.binary.resolve(strict=True), name)
            print('PASS', name)
