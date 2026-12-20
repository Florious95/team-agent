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
Never interpret a transport check as a lifecycle pass:

- Pi (`team_smoke`): the real leader starts a worker with a role and sends a
  task. Check the actual system and user fields, MCP tools, physical delivery,
  the client's send_message result, leader consumption, inbox and verified stop.
- Claude Code / Codex (`wire_only`): validate the two-turn protocol using
  Bash echo and a namespaced stdio tool reading the actual candidate version,
  respectively. Neither tests Team Agent worker or leader behavior yet.

## Isolation and diagnostics

The parent binds 127.0.0.1:0, passes the listening descriptor to the sandbox
and closes its copy. The HTTP server, clients and tmux descendants share one
profile: no TCP binds, outbound TCP only to this port, private UNIX sockets,
writes within the case (plus terminal devices), no real home data except the
explicit tool and run paths. The PATH includes an unprivileged copy of the
system ps; setuid /bin/ps cannot run inside the sandbox. Nothing is installed
or edited on the host by the test. A fresh tmux pane must verify the pinned
endpoint, wrong-port and external TCP/UDP denial, failed DNS, rejected missing
or malformed origins, and working ps **before** a client launches.
`--self-test` runs these checks without clients. No network-policy fallback.

The in-memory recorder retains sanitized requests. Failure JSON includes the
wire timeline, paths, header names, payload fields, roles and tool names,
not raw transcripts or authorization values. Temporary files are removed on
normal success and failure. Check the JSON status, not just pane text.

## Adding independent cases

Each provider owns its own `<provider>.py` with `run(case)`. Optionally add
`<provider>.cases` listing distinct case IDs separated by whitespace (default
`smoke`). Each ID runs in a fresh sandbox and is available as `case.scenario`.
Lanes run concurrently; cases within a lane run in order. Set
`case.wire.script` to a function accepting a recorded request and returning
`wire.Reply(text=...)` or `wire.Reply(tool=..., args=..., call_id=...)`.
Optional `namespace`, `delay_ms`, and `hold` (threading.Event) control the
wire response. Requests may overlap: match the current message and tool ID,
not an absolute request index. Execute product actions through the real
leader's native tool; never call a messaging API from a model callback.
