# Offline real CLI checks (opt-in, macOS)

Run on a dedicated macOS test host, **not a workstation with personal provider
configuration**. These checks are not registered with Cargo, nextest, or the
Linux CI tiers. They launch real clients against a local scripted endpoint;
they do not use accounts. They require Python 3.9+ (standard library),
sandbox-exec, lsof, tmux, a built candidate, and the selected real CLIs.
Install clients separately, without signing in. Provide a private npm
`node_modules/.bin` for Claude Code and Codex; Pi and tmux can be in
`/usr/local/bin` or `/opt/homebrew/bin`.

From a disposable checkout on the test host:

```sh
suite=crates/team-agent/tests/e2e/offline/run.py
python3 -IB "$suite" --self-test
python3 -IB "$suite" --bin /absolute/path/to/team-agent \
  --tools /private/prefix/node_modules/.bin --provider all
```

Use `pi`, `claude`, or `codex` instead of `all` for one lane. Each case has
a fresh private tree, home, work directory, tmux socket and pinned TCP port.
`--scratch` must be a short local directory (default `/private/tmp`);
`--timeout` is the per-case deadline in seconds (default 120). Each output
line is JSON. Any failed case or forced process cleanup fails the command.
The manifests run 20 isolated cases (Pi 9, Claude Code 5, Codex 6).
Cases cover multiple checks. Require the first seven flows for each provider,
and the eighth for Pi:

1. Check the worker role in system/developer instructions, not user input,
   and verify the advertised Team Agent MCP tools on actual model requests.
2. Send a task, correlate the real worker's send_message call and result,
   and check both inboxes and the new leader turn.
3. Measure cold sends at 0, 100 and 500 ms after successful start.
4. Exercise immediate responses and a second message during a busy turn.
5. Restart preserving the native session ID and verify another exchange.
6. Require verified stop, empty residuals and fixture cleanup.
7. Start a real leader in a fresh workspace and have it launch its worker.
8. Pi `fork`: once the worker's first turn is on disk, the leader runs
   `agent fork` and messages the new seat in the same shell command. The seat
   must be released, answer once from a new session holding the whole earlier
   exchange, and leave the source session file unchanged. Claude Code and Codex
   forks have no offline case yet.

Codex cannot nest its native shell sandbox under the outer profile on the
tested host. The lane checks each displayed command and target pane before
confirming the exact fixture operation. The outer policy remains enforced.

## Every round

Run `all` and `pi_rpc` (11 more cases) on one candidate, from the checkout root on
the test host. This is not in CI or `scripts/gate.sh`:

```sh
TEAM_AGENT_OFFLINE_BIN="$PWD/target/release/team-agent" \
TEAM_AGENT_OFFLINE_TOOLS=/private/prefix/node_modules/.bin \
/usr/bin/python3 -IB crates/team-agent/tests/e2e/offline/test_offline_contracts.py
```

It must exit 0 and print five `PASS` lines. Run any other lane when its area changes.

## Cold sends before Claude's composer (M42)

`--provider claude_startup --timeout 240` is a separate lane, not part of `all`.
An operator pane runs `start` then `send` with no readiness probe. `--case` runs
one case, so separate invocations can run in parallel; `dialog-rescue`,
`brief-consumed` and `late-boot` may need the full 90-120 s rescue window.

- `ready`, `cold-0`, `code-mode`, `slow-boot`: one native turn, exactly once.
  Claude refuses Code Mode behind a gateway, so `code-mode` measures boot time
  and chrome only. It cannot show the Code Mode confirmation.
- `late-boot`: the composer appears after `start` has stopped polling. `send`
  must deliver promptly once it is there, or refuse and keep the message.
- `dialog-0`, `dialog-settled`: Claude's own API-key confirmation holds the
  composer. `send` must not claim physical delivery or answer the dialog. The
  message stays in the inbox, and a send after the user answers is delivered.
- `dialog-rescue`: the delayed check must not close a lost message as unneeded.
- `dialog-join`, `dialog-restart`: the same dialog meets a seat added to a running
  team, or a stopped seat started again. `start` must not report success.
- `brief-consumed`: a delivered multi-line brief must be recognised as consumed.

## Claude restarts that keep a long session (TA-3)

`--provider claude_resume --timeout 300` is a separate lane, not part of `all`.

- `long`: the worker's answers are longer than the screen, so the resumed session shows no
  `Claude Code` banner. A named start and a whole-team restart with `--session preserve` must
  both exit 0. A message stored while the seat was down stays in the inbox once and is never
  typed. Each later message is one native turn with the old history.

## Pi in a GUI-owned tmux pane (M44)

`--provider pi_frame --timeout 300` is a separate lane, not part of `all`. A GUI runs
the pane: it starts Pi as TUI or `--mode rpc`, bridges the RPC pane (ICANON/ECHO off,
one `pipe-pane` reader, `paste-buffer -r`), and flips modes with SIGTERM and a restart
in the same pane. The fixture sets no private pane option. `--case` runs one case.

- `leader-idle`, `leader-busy`: one native turn per message, sent as one inert JSONL
  frame of at most 1000 bytes. The GUI reader, termios and running tool are untouched.
  The turn shows the sender and the text, never an inbox reference or message ID.
- `leader-fit`, `leader-replies`: text is shown whole up to the frame limit, then as an
  excerpt ending in `[truncated; full message is stored in inbox]`.
- `leader-twins`, `lost-reply`: two messages with the same text are both delivered once.
  If Pi's response is lost, a twin is live only when its own turn is in the transcript.
- `hostile-*`: Pi exits just before the paste, so a shell receives the frame.
  Nothing may execute. Each case ends by proving that ordinary JSON does execute there.
- `prompt-*`: an idle shell prompt gets no bytes. The message waits for Pi.
- `tui-regular`, `startup`, `stale-flags`: terminal flags that mislead a classifier.
- `relay-dead`: a structured seat never falls back to its pane.
- `toggle-leader`, `toggle-shell`, `toggle-child`: TUI, RPC, TUI, RPC with traffic
  before, during and after each switch, and a worker reply after each one. In
  `toggle-shell` the pane PID never changes.
- `foreign-*`: another conversation in the same pane needs an explicit claim.
- `control-*`: the same oracles over a reference sender in the test. They must pass on
  any build. A failure there is a fixture fault, not a product result.

Product assertions accumulate in `product_failures`; an error starting with
`fixture:` means the case proved nothing.

## A team on another computer over SSH (M53)

`--provider ssh_node --timeout 300` is a separate lane, not part of `all`. The runner starts
a throwaway loopback `sshd` for each case, with its own keys and config and an unused port.
A `ssh` wrapper on the case's PATH adds `-F <case config>`. The real `~/.ssh` is never used.
Each side has its own home, workspace and tmux directory. Teammates use the `fake` provider.

- `control`: the server, both homes, the fake teammate, a pane-led team there and the
  simulated disconnect. It must pass on any build. A failure is a fixture fault.
- `journey`: register, start from a local role file, add, clone, stop, start, restart,
  message, collect the reply, restart and stop the team, remove the node.
- `refusals`: unknown node, dead port, unknown host key, no Team Agent there, wrong use.
- `disconnect`: the client dies after the work is done. The result is
  `node_outcome_unknown`, and a send retried with its message ID is stored once.
- `pane-led`: a team led from a pane there accepts mail, refuses lifecycle commands,
  and changes leader only through an explicit takeover.

In every case but `control`, a local team with the same names must stay unchanged.
`e2e/test_offline_ssh_node.py` runs the lane when `TEAM_AGENT_OFFLINE_BIN` is set.

Both sides are one machine, account and binary. A pass does not prove a cross-machine
network, version skew, a real login environment, provider login or keychain access.

## Replies return from the other computer (M54)

`--provider node_return --old BASELINE --timeout 600` is a separate lane, not part of `all`.
`BASELINE` is a 1650860e build, used by the `skew-*` cases. The leader is a real Pi opened with
`team-agent pi`; the worker is a real Pi started with `--node` and a local role file. The scripted
model keeps no state: the leader's shell runs the `team-agent` command it was typed, and the worker
calls its real `send_message` and `report_result`. Without a command from the leader, each reply must
be in the terminal, the leader's Pi transcript, its model input and the local inbox, once.

- `control`: no M54 behaviour. The link, both clients, the worker's role and tools, the four
  checks above and manual collection from a plain shell. It must pass on any build.
- `journey`: automatic replies, workspace registration, holder, one of two teammates stopped,
  the last one stopped, start again, team stop.
- `outage`, `outage-long`, `lost-receipt`: three replies sent while the link is down; more than five
  minutes without it (one notice); a start whose answer is lost.
- `crash`: the waiting process is killed while waiting, and as soon as a page was fetched, a reply was
  stored, or it was typed. The kill follows an observed state, so it is close to the step, not exactly on it.
- `leaders`, `shell`: a second leader and a plain shell never move the replies; an explicit claim does.
- `hostile`, `bad-peer`, `unreadable`: forged origins and active text; dishonest or endless answers
  and a lost mailbox; a mailbox position that cannot be read.
- `away`, `local-stop`: node removed, leader gone, local team stopped. The remote team goes on.
- `skew-*`: a new build with a 1650860e node, and the reverse.

Failures listed in `failures` (error `product: ...`) are product results. An error starting with
`fixture:` proves nothing. A build without M54 fails every case but `control` and `skew-old-here`.
`e2e/test_offline_node_return.py` runs the lane with `TEAM_AGENT_OFFLINE_BIN` and `TEAM_AGENT_OFFLINE_OLD`.

### Two computers

`cross_computer.py --bin CANDIDATE --old BASELINE [--host macmini] [--case NAME]`, run on the MacBook, drives
the same cases with the leader there and the worker on the Mac mini. It is not a lane and is never collected
by the regular regression. Build on the Mac mini; the MacBook only runs the finished binary. The baseline
control runs first, and a failure there stops the run. The product reaches a throwaway `sshd` through a local
tunnel that belongs to the test; dropping the tunnel is the outage. Each side has its own mock model and
sandbox. Before and after, both computers must show the same port 9900 owner, `~/.ssh` file sizes and
times (contents are never read), installed binary, account-wide node file and proxy settings.
This does not cover the installed candidate or the account's real login: that is segment B, after the merge.

## What `leaders` and `locate` cost the caller (M75)

`--provider observation --timeout 300` is a separate lane, not part of `all`. Real Pi leaders run each command
with their own shell tool. Sizes are UTF-8 bytes of the tool result in the next model request, limit 8192.

- `leaders`: one conversation leads three teams, another leads one. With 1300 registrations of deleted temporary
  workspaces and 63 other stale entries, `--all` must refuse and change nothing; the search it names must work by
  team, pane and conversation. Starting a fourth team removes exactly the 1300. `--all` must still refuse.
- `locate`: one seat stopped, one killed, one team finished. The default lists the live and the killed seat and
  counts the rest. A finished team too large to print never blocks it. The stopped seat starts again and answers.

Failures listed in `failures` (error `product: ...`) are product results. Any other error proves nothing.
The large finished team is written into the case's own state file while no command runs.
`e2e/test_offline_observation.py` runs the lane when `TEAM_AGENT_OFFLINE_BIN` is set.

## Isolation and diagnostics

The parent binds 127.0.0.1:0, passes the listening descriptor to the sandbox
and closes its copy. The HTTP server, clients and tmux descendants share one
profile: no TCP binds, outbound TCP only to this port, private UNIX sockets,
writes within the case (plus terminal devices), no real home data except the
explicit tool and run paths. Setuid /bin/ps cannot run inside
the sandbox, so the harness calls an unprivileged copy, `ps/ps` in the case, by
path. The `pi` lane keeps that copy off PATH: a seat there must find the system
ps, be refused it, and still use its team tools (`seat_ps` in the report). Only
the leader's `stop` and `restart` borrow the copy, one command at a time, listed
with the reason in `leader_ps_exceptions`. Every other lane still has the copy
on PATH, so its result says nothing about a seat without one. Nothing is installed
or edited on the host by the test. A fresh tmux pane must verify the pinned
endpoint, wrong-port and external TCP/UDP denial, failed DNS, rejected missing
or malformed origins, and working ps **before** a client launches.
`--self-test` runs these checks without clients. No network-policy fallback.
Only the SSH lanes (`ssh_node`, `node_return`) allow two more loopback ports: its `sshd` and a port that refuses
connections. That `sshd` runs outside the profile; every command it accepts enters it.

The in-memory recorder retains sanitized requests. Failure JSON includes the
wire timeline, paths, header names, payload fields, roles and tool names,
not raw transcripts or authorization values. Temporary files are removed on
normal success and failure. Check the JSON status, not just pane text.

## Adding independent cases

Every `<lane>.py` here with a top-level `run(case)` is a lane: `--provider <lane>`
finds it, with no edit to the runner, the shared core or another lane. `all` stays
the Pi, Claude Code and Codex matrix. The host reads these two optional
literals without importing the lane:

- `NATIVE = "grok"`: the real command whose `--version` is reported (default: the lane
  name). Use `None` when the lane installs a scripted peer into `case.root / "bin"`.
- `DIRS = ("grok-home",)`: extra private directories, created in `case.root`.

A client installed outside `--tools` is passed as `--prefix DIR` (at most two). The
sandbox may read it but not write it, and its `bin` and `.local/bin` go on PATH.
Scripted peers from `tests/fixtures/m52` are copied to `case.root / "code"`. Set
`case.wire.models` if the client lists models at `/v1/models` first.

Optionally add
`<provider>.cases` listing distinct case IDs separated by whitespace (default
`smoke`). Each ID runs in a fresh sandbox and is available as `case.scenario`.
Lanes run concurrently; cases within a lane run in order. Set
`case.wire.script` to a function accepting a recorded request and returning
`wire.Reply(text=...)` or `wire.Reply(tool=..., args=..., call_id=...)`.
Optional `namespace`, `delay_ms`, and `hold` (threading.Event) control the
wire response. Requests may overlap: match the current message and tool ID,
not an absolute request index. Execute product actions through the real
leader's native tool; never call a messaging API from a model callback.
