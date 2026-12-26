# Team Agent operator reference

Canonical source: `docs/reference/team-agent-operator.md`. The two packaged mirrors under `skills/team-agent/docs/reference/` and `skills/team-agent/references/` are byte-identical; update the source and synchronize both, never maintain divergent operating instructions.

<!-- command-coverage:normative-start -->
## Normative command inventory and compatibility accountability

The current daily forms below are coverage authorities, not permission to execute every command. Provider/permission choices, scope, caller, session and capability guards in this guide still apply. New forms remain honestly `declared_gap` until the strict source/assertion/negative-twin evidence exists; successful Help or a separate finite journey is not automatic promotion. Every compact-Skill command must belong to exactly one coverage bucket.

### Current documented forms
```text
team-agent --version
team-agent node add build builder --workspace '~/project'
team-agent node list --json
team-agent node remove build
team-agent start reviewer --node build --team review
team-agent send reviewer "Review this change" --node build --team review --json
team-agent status --node build --team review --json
team-agent claim-leader --confirm
team-agent pi
team-agent agy
team-agent start
team-agent start AGENT --provider PROVIDER --model MODEL --session fresh
team-agent start reviewer
team-agent start reviewer --provider pi
team-agent stop <agent>
team-agent agent clone reviewer --as second-reviewer --workspace . --team project-team
team-agent agent fork reviewer --as continued-reviewer --workspace . --team project-team
team-agent agent remove reviewer --confirm --workspace . --team project-team
team-agent agent reset reviewer --discard-session --workspace . --team project-team
team-agent agent restart reviewer --session preserve --workspace . --team project-team
team-agent doctor --workspace . --json
team-agent inbox leader --workspace . --team project-team -n 3
team-agent models --provider NAME
team-agent models --provider agy
team-agent models --provider claude
team-agent models --provider codex
team-agent models --provider grok
team-agent models --provider pi
team-agent profile init my-api --auth-mode compatible_api --workspace .
team-agent restart reviewer --workspace . --team project-team
team-agent route add pi -- --verbose
team-agent route clear pi
team-agent route disable
team-agent route enable
team-agent route set pi -- --mode rpc
team-agent route show pi --json
team-agent route status --json
team-agent send reviewer "Review the current change and report the main risk." --workspace . --team project-team
team-agent send reviewer "Review this change" --workspace . --team project-team
team-agent send reviewer --workspace . --team project-team --file task.md
team-agent send reviewer --workspace . --team project-team --stdin <<'EOF'
team-agent send worker '/compact' --bare --workspace . --team project-team
team-agent send --targets worker '/compact' --bare --workspace . --team project-team
team-agent send worker --bare --workspace . --team project-team -- '/compact retain unresolved issues'
team-agent start --from ./my-team --workspace . --team project-team
team-agent start --from .team/current --workspace . --team project-team
team-agent start --help
team-agent start --workspace . --team project-team
team-agent start reviewer --provider pi --bypass false --role "You are a code reviewer."
team-agent send reviewer "Review this change"
team-agent start auditor --role-file /absolute/path/to/auditor.md
team-agent start reviewer --effort high --bypass false
team-agent start reviewer --effort high --bypass false --workspace . --team project-team
team-agent start reviewer --workspace . --team project-team
team-agent status --json
team-agent stop --workspace . --team project-team --json
team-agent stop reviewer
team-agent stop reviewer --workspace . --team project-team
team-agent team --help
team-agent team restart --session preserve --workspace . --team project-team
team-agent team restart --workspace . --team project-team
team-agent team restart --workspace . --team project-team --json
```

### External Leader pairing
In Codex App, run:

    team-agent pair-leader codex

For an existing Pi TUI or RPC session in tmux, run this in that session (no extension required):

    team-agent pair-leader pi

Only for an explicit extension-based RPC bridge, export the optional extension and load it with `pi --mode rpc -e ./pi-inbound.ts`:

    team-agent structured pi-extension > ./pi-inbound.ts

### Native worker arguments
Every worker provider except `fake` accepts a list of literal strings in role front matter, for example `cli_args: ["--add-dir", "shared notes"]` for Claude. A named start replaces the entire list with `--cli-args JSON`; omit it to keep the list, or use `[]` to clear it. Stop the worker before changing arguments. Unknown flags go to the provider; use Team Agent’s `--model`, `--effort` and `--bypass` options instead of overriding managed flags. Never put secrets in arguments: they appear in role files, state and launch logs.

    team-agent start reviewer --provider claude --cli-args '["--add-dir","shared notes"]'
    team-agent agent start reviewer --cli-args '[]'

Route keys: `claude`, `codex`, `copilot`, `gemini_cli`, `grok`, `pi`, `agy`, `cursor`, `kiro`, `codex_app_server`, `claude_stream`, `grok_acp`, `cursor_acp`.

Routes apply to future launches of leaders and workers. Leaders and legacy workers receive literal arguments immediately after the executable. Contract workers skip managed flags, list the omissions in `route_ignored`, and receive the remaining route before the role’s `cli_args`, after managed options (before the final `stdio` or `acp` where applicable). Terminal aliases share their public key; structured workers have separate keys. Clear new keys before downgrading. Routes are stored in plain text; never route secrets.

    team-agent route set agy -- --add-dir shared

### Pi RPC workers
For a new worker, request native RPC directly in tmux:

    team-agent start reviewer --provider pi --cli-args '["--mode","rpc"]'

Use ordinary `send`. The prompt omits the inbox reference; a truncation notice means the full message is in the inbox. For a bidirectional JSONL client, set `TEAM_AGENT_PI_RPC_RELAY=1` on the first start instead. Only relay seats support:

    team-agent pi-rpc attach reviewer --team TEAM

### Supplemental canonical forms and negative probes — NOT blanket execution authorization
The following forms supplement the daily recipes. Intentionally invalid flag combinations remain negative probes, not supported operational advice. Historical compatibility evidence is not renamed to claim coverage for canonical spellings; new forms require their own evidence.

```text
team-agent start <agent> --role-file <file>
team-agent start reviewer --role-file .team/current/agents/reviewer.md --workspace .
team-agent approvals
team-agent approvals <agent_id>
team-agent approvals [coder]
team-agent claim-leader
team-agent claude
team-agent agent clone <source> --as <new>
team-agent codex
team-agent codex --dangerously-bypass-approvals-and-sandbox
team-agent doctor
team-agent agent fork <source> --as <new>
team-agent inbox <agent_id> -n 3
team-agent inbox coder -n 3
team-agent profile doctor <name> --workspace . --json
team-agent profile init <name> --auth-mode subscription --workspace .
team-agent profile init claude-default --auth-mode subscription --workspace .
team-agent profile init codex-default --auth-mode subscription --workspace .
team-agent profile init deepseek --auth-mode compatible_api --workspace .
team-agent profile show <name> --workspace . --json
team-agent profile show deepseek --workspace . --json
team-agent start --from .
team-agent start --from ./roles --team alpha
team-agent start --from .team/alpha
team-agent start --from .team/current
team-agent start --from <dir>
team-agent start --from <plain-text-team-dir>
team-agent agent remove <agent> --workspace . --confirm
team-agent agent reset <agent> --discard-session
team-agent restart
team-agent restart .
team-agent restart . --allow-fresh
team-agent restart . --team <session_name_or_team_name>
team-agent send --task task_initial "Start"
team-agent send --watch-result
team-agent send --watch-result coder "Do the bounded task"
team-agent send TO MESSAGE
team-agent send reviewer "..."
team-agent stop --workspace .
team-agent start <agent>
team-agent start <agent_id> --workspace .
team-agent start coder --workspace .
team-agent status
team-agent status --detail --json
team-agent status coder
```

The exact test binary's root Help complements this marked inventory; it does not authorize model launches or convert untested forms into covered claims.
<!-- command-coverage:normative-end -->

Only the authorized Leader operates team lifecycle. Check the chosen binary's `start --help` and `team --help`; an old installed CLI or a reused candidate version string is not proof of the intuitive surface. Do not silently install, switch binaries or copy credentials to make an example work.

Open an Antigravity Leader with `team-agent agy`. Team Agent launches the public `agy` command on PATH and supplies a private agent file for that session. The Leader uses the `team-agent` CLI, not a team MCP server. Pass native options after `--`. An `agy` leader or worker can select one `--agent NAME`. Team Agent reads `.agents/agents/NAME.md` in the project first, then `~/.gemini/config/agents/NAME.md`, and builds a private copy with the original tools and instructions. A worker’s role selection overrides the route. Leaders reject two selections. `--add-dir` can repeat; `--settings` is managed. Kiro does not support a custom worker `--agent`.

For an Antigravity worker, use `provider: agy` and choose a model ID from `team-agent models --provider agy`. The model ID controls reasoning effort; a separate effort setting is ignored.

## Operate a team over SSH

Use `node add NAME SSH_TARGET [--workspace REMOTE_DIR]` with a configured SSH alias, `user@host` or `ssh://[user@]host[:port]`. Verify host trust in your terminal first. Registration checks noninteractive login and the remote Team Agent protocol, not workspace existence. The current local workspace stores the address and optional remote directory in `.team/nodes.json`. Register again in each workspace after upgrading; the old global file is ignored. `node list` and `node remove NAME` work locally. Removing a node ends automatic replies here without stopping its remote teams. All three accept `--json`.

Put `--node NAME` after the operation on start, stop, restart, team, agent, send, schedule, status, inbox, locate, leaders, doctor, approvals, profile, claim-leader, models or migrate. There is no local fallback. Use absolute remote paths or quote `'~/project'` so the remote login expands it. Supply `--workspace` if none was registered. Message files, stdin and role files are read locally. Provider launch and installation are local operations.

A remote team has a mailbox leader, not a leader pane. When a single local team leader starts or claims it, member replies arrive in that conversation automatically, labelled with the node. Sending alone never redirects replies. Otherwise use the returned `reply_command` once; keep the same node on follow-ups. Use `team-agent claim-leader --node NAME --team TEAM --confirm` only for an authorized takeover. If the connection drops after submission, check remote status before repeating a mutation. A send can be retried with identical content and the same `--message-id`.

## Configure once, use start/stop

A source directory contains `TEAM.md` and at least one role:

```text
my-team/
  TEAM.md
  agents/reviewer.md
```

The body of `TEAM.md` is the team goal. Each role body contains instructions; the filename stem is the default agent ID. Record the user's provider and boolean bypass decisions for a new plan. From the native Leader tool context in the workspace:

```sh
team-agent start --from ./my-team --workspace . --team project-team
team-agent start --workspace . --team project-team
team-agent send reviewer "Review the current change and report the main risk." --workspace . --team project-team
team-agent inbox leader --workspace . --team project-team -n 3
team-agent stop --workspace . --team project-team --json
```

`start AGENT` can create an ad-hoc seat without pre-existing files, or adopt its existing role document. Team creation from `--from` uses a complete source. Later team start preserves explicitly stopped members and leaves verified live seats unchanged; `start AGENT` explicitly reactivates one seat. Start is not permission to repair corrupt ownership. A no-op does not synchronize role bodies, apply new launch settings or prove tool/business readiness. A queued send is not completion; wait for a natural reply/result.

## Scope and deterministic targets

- Pin `--workspace PATH` and `--team KEY` when operating outside the selected team, across workspaces or when several teams exist.
- `start reviewer.v2` is an agent, even if that directory exists. Team sources use `--from DIR`, `team start DIR` or explicit path syntax such as `./my-team`.
- `restart ID` selects an agent; a same-named directory causes conservative refusal. `agent restart ID` removes the ambiguity.
- Explicit missing paths, unknown flags, conflicts and extra arguments refuse; do not try a guessed CWD or takeover instead.
- `--dry-run` on start/restart has no lifecycle effects. A proposed plan is not final lock-held admission. No eligible targets returns nonzero with the selected scope and skipped seats, not a successful start.

## User decisions and compatibility

Honor explicit provider, model, effort and bypass choices. The unified resolver reports omitted decisions in `defaulted`; provider defaults to a supported leader provider or Pi, bypass to false, and native model/effort defaults are used only where the provider admits them. False preserves native permissions; it is not a read-only or sandbox guarantee. Use supported `models --provider NAME` discovery and retain exact model IDs. If more than 10 match, only the count and a `--search` hint are shown; narrow the query until the IDs appear.

Traditional minimal Markdown remains accepted by the original compiler. Omitted values use the same safe declaration defaults: provider falls back to Pi, bypass to false, and unset model/effort are left to the provider where admitted. Codex and Grok workers run only through their contract leaves, which require an exact model ID from `team-agent models --provider codex|grok`; an unset model is refused, never guessed. Team Agent does not infer a role model from TEAM defaults. Contract leaves use only an explicit role effort; legacy explicit TEAM provider_effort remains supported for non-Pi legacy roles (Claude, Copilot, Gemini); do not invent an effort for unspecified roles.

Supported role metadata:
- `agent_id` (legacy `name`) and `role` identify the seat.
- `provider`, `model`, `effort`, and boolean `dangerously_skip_permissions` select intentional launch settings.
- `auth_mode` and `profile` refer to local provider configuration.
- `communication_mode` selects an admitted communication contract.
- Historical `tools`, `permission_mode` and `label` do not restrict worker tools or permissions.

## Add or wake with start

One `start AGENT` contract creates absent seats, adopts existing role files, and resumes stopped seats. No prewritten file or repeated provider/bypass decision is required for an ad-hoc start. Receipts include `session_policy`, an effective `declaration`, and the `defaulted` field list:

```sh
team-agent start reviewer --provider pi --bypass false --role "You are a code reviewer."
team-agent send reviewer "Review this change"
```

Read executed steps directly in `steps[]` rather than `steps[].receipt`; optional empty lists are omitted. Start does not send a task. The success receipt’s `task_note` confirms that no task message was sent. Use `team-agent send` in the same workspace and team, then wait for a reply. Use either `--role ROLE_DEFINITION` or trailing role text, not both. Either sets the agent’s standing instructions and overrides the body selected by `--role-file PATH`, not the `role` label in the front matter.

To import a declaration instead:

```sh
team-agent start auditor --role-file /absolute/path/to/auditor.md
```

An imported external role goes into this team's `agents/ID.md`; the original stays untouched. A file already at that destination is used in place. Explicit CLI fields override the selected declaration. Omitted existing fields and role instructions remain unchanged; genuinely omitted defaults are identified in receipts.

`leader-role` manages supplemental instructions for future Leader launches only. It neither changes worker roles nor sends tasks.

Hidden spelling aliases delegate directly to `start AGENT`. There is no second strict-add contract and no start `--force` option. Unknown ownership or liveness refuses rather than granting permission to replace a process.

## Change a registered seat

```sh
team-agent stop reviewer --workspace . --team project-team
team-agent start reviewer --effort high --bypass false --workspace . --team project-team
```

Stop first before applying edited instructions or launch settings. A running seat with requested changes or known drift refuses rather than claiming a successful no-op. `--bypass` requires explicit true/false. A stopped seat may change provider/model with `start AGENT --provider PROVIDER --model MODEL --session fresh`. Its logical ID and history are retained. Provider changes under preserve or auto refuse and instruct fresh. A live seat with identical configuration is a no-op; any changed configuration or fresh-session request requires `stop AGENT` first.

The original role/spec transaction and provider admission remain authoritative. A failure can follow a committed declaration or uncertain launch; never assume a partial/unknown native replacement was rolled back or is safe to retry. Inspect the exact scoped receipt, status and doctor first.

## Restart and session policy

```sh
team-agent restart reviewer --workspace . --team project-team
team-agent team restart --workspace . --team project-team
# Strict continuation: refuse before stop if known continuation evidence is absent.
team-agent agent restart reviewer --session preserve --workspace . --team project-team
team-agent team restart --session preserve --workspace . --team project-team
```

New agent/team restart defaults to **auto**: proven resume when possible, otherwise only the provider's existing legal fresh path. Auto is not a guarantee of saved memory, reset permission or a fallback around native capability refusal. Preserve requests strict continuation. Start defaults to preserve for existing resumable context. Contextless seats and legacy providers without resume support start fresh and report `op=fresh`; launch timestamps and pending IDs alone do not require continuation. `start AGENT --session fresh` explicitly creates a new native session while retaining old history. Fresh and `--allow-fresh` cannot be combined. The old bare/explicit-path restart bridge retains its original preserve default and output.

Single-agent restart checks scope, role/session backing and capabilities before stop; only confirmed stop allows start. On partial failure, report actual completed steps and inspect; do not blindly reset or replay. Team restart does not reactivate explicitly stopped seats. Whole-team start also preserves explicit stops; use `start AGENT` for an intentional wake-up.

Managed sends never wait for peer startup or MCP handshake evidence: a live, identity-verified pane receives paste + Enter immediately. Physical delivery is not proof of business acceptance.

## Explicit agent operations

```sh
team-agent agent remove reviewer --confirm --workspace . --team project-team
# Only after explicit authorization to discard this worker's context:
team-agent agent reset reviewer --discard-session --workspace . --team project-team
team-agent agent clone reviewer --as second-reviewer --workspace . --team project-team
team-agent agent fork reviewer --as continued-reviewer --workspace . --team project-team
```

Remove/reset/clone/fork retain original confirmation, ownership and provider-capability gates. Clone copies configuration; fork is a new-seat continuation only where admitted. `--in-place` is unsupported. Unsupported native lifecycle is a refusal, never permission to silently use a legacy engine. Reset does not erase every native provider archive and must not be incident recovery's first response.

## Profiles and custom models

Profiles keep authentication/endpoints outside role text. Imported roles use this team's/workspace's profiles, not the external role's original directory. Prepare a named profile locally through public commands; never discover, copy or print external credentials:

```sh
team-agent profile init my-api --auth-mode compatible_api --workspace .
```

A role may explicitly reference `auth_mode: compatible_api` and `profile: my-api`, with the user's chosen provider/bypass. Profile model applies only when the role has no explicit override. Subscription and custom-API capabilities differ; follow actual provider admission, not a generic promise.

## Send multi-line messages

For ordinary single sends, `--json` gives `ok`, `status`, `recipient` and `message_id`. `sent` means submitted, not read. `stored` does not prove a new submission. Check errors, pending submission and duplicate indicators; for batches read `results`. Request `--detail` when sending to retain delivery evidence and `dedupe_key`. Never resend to get details.

Choose exactly one source: positional `MESSAGE...`, `--file PATH` or `--stdin`. Files are read relative to the calling directory; stdin is read until EOF. Both require nonempty UTF-8 without NUL and preserve all whitespace, including trailing newlines. Framing, `--mailbox`, `--targets` and receipts work as for positional messages.

For multi-line text, prefer a quoted heredoc so the shell does not expand variables or commands. Use the file form instead if the task is already saved:

```sh
team-agent send reviewer --workspace . --team project-team --file task.md
team-agent send reviewer --workspace . --team project-team --stdin <<'EOF'
Review the changes.
Report the main risk and suggest a fix.
EOF
```

## Native REPL input: `--bare`

`--bare` removes message framing, not addressing safeguards. It is only for a trusted leader/operator sending one live, roster-bound non-leader worker a native input line. It is not exposed by MCP. Ordinary tasks must continue to use framed send.

```sh
team-agent send worker '/compact' --bare --workspace . --team project-team
team-agent send --targets worker '/compact' --bare --workspace . --team project-team
team-agent send worker --bare --workspace . --team project-team -- '/compact retain unresolved issues'
```

Only Claude, Codex and Pi are supported, including their existing canonical aliases. The content must be nonblank, one line, at most 512 UTF-8 bytes, without control characters or Unicode line separators. Admitted bytes, including surrounding spaces and a trailing semicolon, are preserved. The `--` terminator makes every following token payload, even `--socket`, `--json` or `--bare`. There is no `--raw` alias.

`--bare` works with `--file PATH` or `--stdin` under the same rules. A trailing newline is rejected, not trimmed. To send `/compact` via stdin, pipe `printf %s /compact` rather than using `echo` or a heredoc.

Bare refuses mailbox delivery, leader targets, fanout, unmanaged `--socket`/`--pane` addressing, `--dialect` overrides, and `--task`, `--presentation-sink`, `--message-class`, `--case-id`. Use the existing comma-based `--targets worker` syntax, not a JSON array. The lifecycle commands `/exit` and `/quit` are refused; use `team-agent stop <agent>` instead.

Physical delivery requires an empty, idle native composer and verified target ownership. A busy/draft/modal/unknown surface is refused without clearing user input. Claude and Codex use unbracketed `paste-buffer -r`; Pi uses `-p -r` to avoid slash autocomplete consuming Enter. The original payload has no heading, token or Codex newline trailer; after a 100 ms floor, the owned live composer is checked and exactly one native Enter is sent. Never treat shell metacharacters as shell code.

The existing inbox JSONL remains the audit source: original content, sender, target and submission evidence are retained with `framing: "bare"`. No `events.jsonl` is created. Explicit message ids retain duplicate protection; changing framing under the same id yields `request_id_conflict`. Anonymous sends remain separate invocations. After a post-paste uncertainty, do not resend or clear the composer automatically.

In `--detail`, `accepted: null` remains authoritative: physical submission is not proof of native-command completion. Bare does not update `first_send_at`, task attribution or session identity. A detailed success receipt reports `session_binding: "not_reobserved"`; a session-changing command such as `/clear` may leave the previous observed session id stale. Use lifecycle-managed reset/start for state-tracked session changes; bare does not guarantee later resume continuity.

## Observe and finish

**Do not poll.** Never run `inbox`, `status` or `doctor` repeatedly, in sleep/retry loops, or as repeated tool calls. Live messages are pushed directly to terminals. Finish the current work, stop issuing tool calls, and wait for a new incoming message. Run a deliberate inspection again only after a new event, relevant state-changing action, or explicit user request; an empty inbox or busy status is not a reason. Mailbox-only messages require deliberate history review.

Inbox JSON omits storage metadata from message rows but keeps the content, result envelope, sender origin and submission evidence. Look for this reminder in `--help` only. Results and errors have no extra footer or JSON guidance key.

For **programs only**, `team-agent inbox leader --after 0 -n 3 --json` reads the first three committed messages in order. Use `--after end --wait 60` instead to wait for new messages only. The optional wait is 1–3600 whole seconds; an empty page on timeout is success, not evidence of failure. Agents still wait for pushed replies.

Save the messages before saving the top-level `cursor`. Pass it unchanged to `--after` for the same team and recipient. Each row also has a cursor for resuming partway through a page. Reads do not consume messages; deduplicate by `message_id`. If a cursor is no longer found, explicitly choose whether to replay from `0` or skip to `end`. Legacy flat files are visible only in ordinary inbox reads.

`status` / `team status` expose the concise node projection; only `--detail --json` adds `contract_seats` tool evidence outside the nodes. Use `doctor` for diagnosis. Check actual readiness and returned recovery actions; unknown evidence is not a stopped/live proof. Stop with `stop --workspace PATH --team KEY --json` and verify scoped residual sessions, processes and owned files. Protect parent/sibling/shared resources.

Workers have only `send_message`, `report_result` and optional `get_team_status`. Report completion through `report_result`; do not promote a worker to lifecycle operator. See [nested teams](https://github.com/Florious95/team-agent/blob/main/skills/team-agent/references/team-in-team.md) and [recovery](https://github.com/Florious95/team-agent/blob/main/skills/team-agent/references/recovery-runbook.md).

## Legacy command bridges

Existing scripts may retain hidden compatibility spellings, but new instructions use the canonical start/stop/team/agent forms above. The start aliases share one resolver, defaults, session policy, no-op/refusal rules and receipts. Bare/explicit-path legacy restart preserves its separate documented default. Startup evidence remains authoritative.
