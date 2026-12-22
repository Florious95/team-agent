"""Hermetic transport, transcript-reader rendezvous and process cleanup for wp_t2."""
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import traceback

SEATS = ('a-fresh', 'b-good', 'c-recover', 'd-missing', 'e-conflict', 'z-broken')
SIDS = {seat: f'00000000-0000-4000-8000-{i:012d}' for i, seat in enumerate(SEATS[1:5], 1)}

def events(ws):
    return [json.loads(line) for line in (ws/'.team/logs/events.jsonl').read_text().splitlines()]

def transcript(ws, seat, sid):
    return json.dumps(dict(type='user', sessionId=sid, cwd=str(ws),
                           content=f'You are Team Agent worker `{seat}`.')) + '\n'

def executable(path, script):
    path.write_text(script)
    path.chmod(0o700)

def exercise(root, cli):
    ws, home, bin_dir, sockroot = (root/k for k in ('w', 'h', 'b', 's'))
    for directory in (ws/'agents', home/'old', bin_dir, sockroot, ws/'.team/runtime/t2', root/'args'):
        directory.mkdir(parents=True)
    state_path = ws/'.team/runtime/state.json'
    session = 't2-postflight'
    projects = home/'.claude/projects'
    projects.mkdir(parents=True)
    recovered = projects/re.sub('[^a-zA-Z0-9]', '-', str(ws))/(SIDS['c-recover']+'.jsonl')
    recovered.parent.mkdir()
    (ws/'TEAM.md').write_text('---\nname: t2\nobjective: Observe restart\n---\nOffline team.\n')
    rows = {}
    for seat in SEATS:
        provider = 'claude_code' if seat in SIDS else 'fake'
        (ws/'agents'/f'{seat}.md').write_text(f'---\nagent_id: {seat}\nrole: {seat}\nprovider: {provider}\n---\nOffline role.\n')
        row = dict(agent_id=seat, status='running', provider=provider, auth_mode='subscription',
                   window=seat, spawn_cwd=str(ws), claude_projects_root=str(projects))
        if seat in SIDS:
            sid = SIDS[seat]
            path = home/'old'/f'{seat}.jsonl'
            path.write_text(transcript(ws, seat, sid))
            row.update(session_id=sid, rollout_path=str(path), first_send_at='2025-01-01T00:00:00Z',
                       captured_at='2025-01-01T00:00:00Z', captured_via='fs_watch', attribution_confidence='high')
            if seat == 'd-missing':
                row['_pending_session_id'] = sid  # never broad-scan a sibling's FIFO
        rows[seat] = row
    (ws/'.team/runtime/t2/team.spec.yaml').write_text('team: {name: t2}\n')
    team = dict(team_key='t2', team_id='t2', team_dir=str(ws), team_name='t2', tmux_endpoint=str(sockroot/'sock'), session_name=session, agents=rows)
    state_path.write_text(json.dumps(dict(team, active_team_key='t2', teams={'t2':team})))
    env = dict(HOME=str(home), PATH=os.pathsep.join((str(bin_dir), '/usr/bin', '/bin')), SHELL='/bin/sh',
               TMPDIR=str(root), TEAM_AGENT_TEST_TMP=str(root), TMUX_TMPDIR=str(sockroot), TERM='xterm', LANG='en_US.UTF-8',
               TEAM_AGENT_RESTART_SESSION_CAPTURE_DEADLINE_MS='0', TEAM_AGENT_RESTART_READINESS_DEADLINE_MS='1500',
               T2=str(root), REAL_TMUX=shutil.which('tmux'), USER=os.environ.get('USER', 'test'))
    # Do not forward the caller's provider directories or tmux/Team Agent identity.
    (bin_dir/'team-agent').symlink_to(cli)
    # Prevent a login shell from replacing the allowlisted worker PATH via
    # system startup files (e.g. path_helper on macOS). No real provider runs.
    executable(bin_dir/'sh', '''#!/bin/sh
if [ "$1" = -lc ]; then shift; exec /bin/sh -c "$@"; fi
exec /bin/sh "$@"
''')
    executable(bin_dir/'claude', '''#!/bin/sh
seat=$(tmux display-message -p -t "$TMUX_PANE" '#{window_name}') || exit 1
printf '%s\\n' "$@" > "$T2/args/$seat"
printf '%s\\n' 'Claude Code (fixture)' '────────────────────────────────────────' '❯' '────────────────────────────────────────'
exec sleep 24
''')
    # The only server is the private one rooted at TMUX_TMPDIR. Fail closed on
    # explicit endpoints outside that root (a production endpoint regression).
    executable(bin_dir/'tmux', '''#!/bin/sh
if [ "$1" = -S ] && [ "$2" != "$T2/s/sock" ]; then exit 97; fi
case " $* " in
  *' new-window '*|*' split-window '*|*' new-session '*)
    case "$*" in *'z-broken'*)
      # The planned last spawn: every admitted replacement is already published
      # and released, and postflight has not run. Rotate the transcripts here.
      if [ ! -f "$T2/rotated" ]; then
        mv "$T2/conflict" "$T2/h/old/e-conflict.jsonl" || exit 1
        rm "$T2/h/old/c-recover.jsonl" "$T2/h/old/d-missing.jsonl" || exit 1
        mkfifo "$(cat "$T2/exact-path")" || exit 1
        cp -R "$T2/args" "$T2/args-at-owner-stamp" || exit 1
        touch "$T2/rotated"; echo ready > "$T2/armed"
      fi
      echo 't2-fixture-spawn-rejected' >&2; exit 1;; esac;;
esac
exec "$REAL_TMUX" "$@"
''')
    (root/'exact-path').write_text(str(recovered))
    (root/'conflict').write_text(transcript(ws, 'intruder', SIDS['e-conflict']))
    trace, failures = [], []
    # A separate FIFO starts the helper only when the tmux shim has installed
    # the exact-path FIFO. Both writer opens block on their respective readers.
    signal_fifo = root/'armed'
    os.mkfifo(signal_fifo)
    def serve():
        try:
            with signal_fifo.open() as armed:
                armed.read()
            sid = SIDS['c-recover']
            while True:
                with recovered.open('w') as stream:
                    log = events(ws)
                    row = json.loads(state_path.read_text())['teams']['t2']['agents']['c-recover']
                    trace.append(dict(row=row, probes=sum(e['event']=='restart.resume_postflight' and e.get('agent_id')=='c-recover' for e in log),
                                      assigned=any('c-recover' in e.get('assigned', []) for e in log)))
                    complete = row.get('rollout_path') == str(recovered) and row.get('session_id') == sid
                    nxt = recovered.with_suffix('.next')
                    if complete:
                        nxt.write_text(transcript(ws, 'c-recover', sid))
                    else:
                        os.mkfifo(nxt)
                    nxt.replace(recovered)  # subsequent opens have a different inode
                    stream.write(transcript(ws, 'c-recover', sid))
                if complete:
                    return
        except Exception:
            failures.append(traceback.format_exc())
    threading.Thread(target=serve, daemon=True).start()
    proc = None
    try:
        proc = subprocess.Popen([cli, 'restart', str(ws), '--team', 't2', '--json', '--detail'],
                                cwd=ws, env=env, start_new_session=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        try:
            out, err = proc.communicate(timeout=23)
        except subprocess.TimeoutExpired:
            raise RuntimeError(f'G4 fixture deadline, not an oracle kill: trace={trace}, events={[(e["event"],e.get("phase"),e.get("agent_id")) for e in events(ws)[-8:]]}, helper={failures}')
        try:
            receipt = json.loads(out)
        except ValueError:
            raise RuntimeError(f'G1-G6 no CLI receipt: {out} {err}')
        if not (ws/'.team/logs/events.jsonl').exists():
            raise RuntimeError(f'G1-G6 no restart ledger: {receipt}; {err}')
        state = json.loads(state_path.read_text())
        print(json.dumps(dict(receipt=receipt, rc=proc.returncode, events=events(ws), trace=trace,
                              rows=state['teams']['t2']['agents'], top=state['agents'], exact=str(recovered),
                              projects=str(projects), root=str(root), ids=SIDS, rotated=(root/'rotated').exists(),
                              args={p.name:p.read_text().splitlines() for p in (root/'args-at-owner-stamp').glob('*')}, errors=failures)))
    finally:
        if proc is not None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.wait()
        subprocess.run([env['REAL_TMUX'], '-S', str(sockroot/'sock'), 'kill-server'], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=2)

if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='p', dir=os.environ['TMPDIR']) as directory:
        exercise(Path(directory).resolve(), sys.argv[1])
