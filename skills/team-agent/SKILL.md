---
name: team-agent
description: Use when the user asks to create, operate, inspect, or stop a Team Agent team. Treat the CLI as the public interface.
requires_team_agent: ">=0.5.0"
---
# Team Agent

Use the authorized **Leader's** native tool context for lifecycle operations. Workers report through their team-scoped MCP tools; loading this skill does not promote a worker to Leader. Operate in the workspace root, not inside another team's role directory.

For an external Leader, run `team-agent pair-leader codex` in Codex App or `team-agent pair-leader pi` in the current tmux-hosted Pi TUI or RPC session, then `team-agent start reviewer --provider pi`. Pi pairs directly in tmux; no inbound extension or relaunch is required. Only for an optional RPC bridge, export `team-agent structured pi-extension > ./pi-inbound.ts` and launch `pi --mode rpc -e ./pi-inbound.ts`; direct MCP tools need `"exposure":"direct"` in mcp.json. Codex queues follow-ups; desktop polling is unverified.

## SSH nodes

Register a trusted SSH host per local workspace with `team-agent node add build builder --workspace '~/project'`. Check `team-agent node list --json`. Add `--node build` to operations and follow-ups; paths are remote except for message and role inputs. If you lead one local team and start or claim a remote team, member replies return automatically to this conversation. Sending alone does not redirect replies. Otherwise use the returned `reply_command` once. `team-agent node remove build` stops local replies, not the remote team.

## Do not poll

Do not run `inbox`, `status` or `doctor` repeatedly: no loops, sleep/retry loops or repeated tool calls. Team Agent pushes live messages directly to terminals. Finish the current work, stop issuing tool calls, and wait for the next incoming message. Check again only after a new event, relevant state-changing action or explicit user request; an empty inbox or busy status is not a reason. Mailbox-only messages require deliberate history review.

The reminder appears in `--help`, not in results or errors.

## Check the actual CLI

Check `team-agent --version`, `team-agent start --help` and `team-agent team --help` before using this guide. Check that `start` lists `--role` before using it. This guide requires the `start`, `stop`, `team` and `agent` surface. A version string or this skill's compatibility floor is not proof those commands exist. If missing, ask for an authorized installation of a supporting build; do not silently switch binaries, rewrite bindings or fall back to an old creation recipe.

## User decisions come first

**Honor the user's provider and permission-bypass choices.** Reuse an explicit user policy when it covers the worker. Omitted bypass retains the role or native default; it does not require another permission decision. Pi has no built-in tool approval gate, so `--bypass true` is accepted without inventing a native flag.

Use existing resources rather than establishing accounts. `team-agent doctor --workspace . --json` reports discovered tools; installed is not authenticated, and an unknown probe is not proof of unavailability. Use `team-agent models --provider NAME` where supported for exact model IDs. For more than 10 matches, follow the `--search` hint to narrow the results. Do not inspect credentials, automatically log in, or silently substitute providers.

| Choice | Explain |
|---|---|
| Pi | Several model catalogs; an explicit model needs a qualified ID such as `openai-codex/gpt-6-luna` |
| Codex / Grok | Every Codex or Grok worker needs an exact model ID from `team-agent models --provider codex` or `team-agent models --provider grok`; existing subscription login only |
| Antigravity (`agy`) | Open a Leader with `team-agent agy` and operate it through the CLI. For a worker, use `provider: agy` and choose the model and effort together from `team-agent models --provider agy`. |
| Claude / other native CLIs | The user's existing workflow, native permissions, model catalog and supported session capabilities |
| Bypass `true` | Fewer interruptions, broader automatic authority |
| Bypass `false` | Native permissions remain; human confirmation may interrupt unattended work |

False is **not** a read-only or sandbox guarantee. Different workers may use different providers; a stopped worker can change provider with `start AGENT --provider PROVIDER --model MODEL --session fresh`, retaining its identity and history. Do not invent a model or effort when the user left it unset.

## Start directly, or prepare a reusable team

Open the intended workspace in a terminal and run `team-agent pi` (or another supported provider). With no live leader, launch automatically publishes the complete leader binding and discovery entry. A live leader on another terminal is preserved. Use `team-agent claim-leader --confirm` only for intentional recovery/preemption; repeated claims refresh the same binding and readiness. Provider `--attach-existing` is a claim alias, not another binding mechanism.

For an ad-hoc worker, no source files are required. Use `team-agent start reviewer` without role text to keep existing instructions or leave a new role body empty. Receipts expose `declaration`, `defaulted`, and `session_policy`. New omitted settings default safely (supported leader provider or Pi, bypass=false, native model/effort where supported); unsupported native capabilities still refuse rather than inventing values.

**Start does not send a task.** To set standing instructions at startup, use `--role` instead. Send the first assignment separately to the same worker in the same workspace and team:

```sh
team-agent start reviewer --provider pi --bypass false --role "You are a code reviewer."
team-agent send reviewer "Review this change"
```

`send --json` normally returns `ok`, `status`, `recipient` and `message_id`. `sent` means submitted, not read; `stored` alone does not prove live delivery. Use `--detail` when sending for the full receipt; never resend just to inspect it.

Wait for a pushed reply only after sending. The start receipt’s `task_note` confirms that no task message was sent. The separate `leader-role` setting only supplements future Leader launches; it never assigns work.

Every worker provider except `fake` accepts a list of literal strings in role front matter, for example `cli_args: ["--add-dir", "shared notes"]` for Claude. A named start replaces the entire list with `--cli-args JSON`; omit it to keep the list, or use `[]` to clear it. Stop the worker before changing arguments. Unknown flags go to the provider; use Team Agent’s `--model`, `--effort` and `--bypass` options instead of overriding managed flags. Never put secrets in arguments: they appear in role files, state and launch logs.

For a native RPC worker, run `team-agent start reviewer --provider pi --cli-args '["--mode","rpc"]'`. This starts `pi --mode rpc` directly in tmux. Use ordinary `team-agent send reviewer "Review this change"`, not `--bare` or a JSON prompt. The inbox reference stays in the RPC `id`, not the prompt. Truncated prompts point to the full message in the inbox.

Only if you need a bidirectional JSONL client via `team-agent pi-rpc attach reviewer --team TEAM`, prefix the **first** start of that RPC seat with `TEAM_AGENT_PI_RPC_RELAY=1`. That seat keeps the relay across restarts, as do pre-existing relay seats. The relay owns Pi's standard streams; its pane is not a native RPC console. This choice does not change leader pairing.

For a reusable team, keep the goal in `TEAM.md` and instructions in `agents/*.md`. The filename stem is the worker's in-team short name:

```text
.team/current/
  TEAM.md
  agents/reviewer.md
```

Record explicit provider and permission choices when needed. This example pins Pi and bypass false:

```markdown
---
provider: pi
dangerously_skip_permissions: false
---
You are a code reviewer focused on regression risks.
```

From the authorized Leader context, select the intended workspace/team:

```sh
team-agent start --from .team/current --workspace . --team project-team
team-agent start --workspace . --team project-team
team-agent send reviewer "Review this change" --workspace . --team project-team
# Only for deliberate history review, not waiting for a reply:
team-agent inbox leader --workspace . --team project-team -n 3
```

The first `start` creates a complete configured team through the original creation path. Later team `start` keeps verified live seats unchanged and preserves explicitly stopped seats; `start AGENT` reactivates the selected seat. It is not a reset. Missing configuration, ambiguous scope or unknown physical identity is a refusal, not permission to overwrite state. `--dry-run` plans without lifecycle effects; final locked admission is still deferred.

Accepted/queued send is **not** the worker's answer. Wait for a natural reply/result. `ok: true` with pending readiness is not business readiness. A live no-op does not synchronize edited role bodies or apply changed launch settings.

Choose exactly one message source: positional `MESSAGE...`, `--file PATH` or `--stdin` (until EOF). File and stdin preserve trailing newlines and require nonempty UTF-8 without NUL. For multi-line tasks, prefer a quoted heredoc to prevent shell expansion, or send a saved file:

```sh
team-agent send reviewer --workspace . --team project-team --file task.md
team-agent send reviewer --workspace . --team project-team --stdin <<'EOF'
Review the changes.
Report the main risk and suggest a fix.
EOF
```

## Native REPL maintenance: --bare

Only a trusted leader/operator may send one live non-leader worker a native input line:

```sh
team-agent send worker '/compact' --bare --workspace . --team project-team
```

Claude, Codex and Pi are supported. `--bare` preserves admitted content without message headers, tokens or added newlines and sends exactly one native Enter. Pi uses bracketed paste to avoid autocomplete consuming that Enter; Claude/Codex do not. It requires an empty idle composer, one nonblank line of at most 512 UTF-8 bytes, and no control characters. It refuses mailbox/fanout/raw endpoint/leader targets and task/presentation flags. `/exit` and `/quit` are refused: use `team-agent stop <agent>`. Ordinary tasks remain framed; MCP exposes no bare option.

The same rules apply to `--bare` with `--file` or `--stdin`: a trailing newline is rejected, not trimmed. Pipe `printf %s /compact` instead of using a heredoc for bare input. There is no `--raw` alias. Unmanaged raw addressing is separate from native-input framing.

Audit stays in the inbox JSONL with `framing: "bare"`; no `events.jsonl` is created. `--message-id` conflicts across framing use `request_id_conflict`; anonymous invocations remain separate sends. After any post-paste uncertainty, do not replay or clear input automatically. In `--detail`, `accepted: null` and `session_binding: "not_reobserved"` mean submission is not native completion or session reconciliation. Bare never marks `first_send_at` or task attribution; session-changing commands may leave the previous observed session id stale. See the [operator reference](references/team-agent-operator.md) for byte, grammar and lifecycle boundaries.

## Stop, wake and restart

```sh
team-agent stop reviewer --workspace . --team project-team
team-agent start reviewer --workspace . --team project-team
team-agent restart reviewer --workspace . --team project-team
team-agent stop --workspace . --team project-team --json
team-agent start --workspace . --team project-team
team-agent team restart --workspace . --team project-team --json
```

| Intent | Rule |
|---|---|
| `start AGENT` | Create, adopt a role, resume a stopped seat, or prove an identical live no-op through one contract |
| `start` | Explicitly activate the selected roster; do not use it unless that activation is authorized |
| `stop AGENT` / `stop` | Retain saved session associations; whole-team stop also checks scoped residual resources |
| `restart AGENT` / `team restart` | Default `--session auto`: resume when proven, otherwise only the original legal fresh fallback. **Auto does not guarantee preserved memory** |
| `--session preserve` | Require available continuation evidence; refuse before stopping when continuation is known unavailable |

Team start/restart preserves explicitly stopped seats; use `start AGENT` when intentionally waking one seat. A same-named directory makes `restart ID` ambiguous: use `agent restart ID`. `reviewer.v2` remains an agent ID; choose a team source with `--from DIR`, `team start DIR` or an explicit path such as `./roles`.

For strict recovery, prefer `team-agent team restart --session preserve --workspace . --team project-team`. Do not convert a refusal or partial/unknown replacement into reset, force or blind retry. Inspect `status`/`doctor` in the same scope first. Native unsupported capabilities remain refusals, never a legacy fallback.

## Add or change one worker

`start` resolves creation, adoption, wake-up and configuration through the same declaration resolver:

```sh
team-agent start auditor --role-file /absolute/path/to/auditor.md

# To change an existing reviewer after its work is done:
team-agent stop reviewer
team-agent start reviewer --effort high --bypass false
```

Explicit CLI fields override the selected declaration; omitted values preserve existing settings or appear in `defaulted`. Use either `--role ROLE_DEFINITION` or trailing role text, not both. Either sets the agent’s standing instructions and overrides the body selected by `--role-file PATH`, not the `role` label in the front matter. Stop a running worker before changing configuration or requesting a fresh session. A stopped provider/model migration uses `team-agent start AGENT --provider PROVIDER --model MODEL --session fresh`; identity and old history are retained. `preserve` refuses provider changes. `fresh` and `--allow-fresh` cannot be combined. Unknown/partial startup does not promise rollback: inspect scoped evidence before retrying.

Use `agent remove/reset/clone/fork` only for those distinct operations; never remove a seat merely to change provider/model. Reset needs intentional approval and `--discard-session`. Remove and reset refuse a seat that is still working: wait for it or `stop` it first (remove also needs `--force` for a running idle seat). Fork requires `--as NEW_ID`, and `--in-place` is not supported. See [the operator reference](references/team-agent-operator.md) for capability, profile, force and import boundaries. Never put secrets in role text or copy authentication from another directory.

## Optional native CLI argv routing

Default OFF; no workspace or provider login is needed to manage routes:

```sh
team-agent route set pi -- --mode rpc
team-agent route enable
team-agent route status --json
team-agent route show pi --json
team-agent route add pi -- --verbose
team-agent route clear pi
team-agent route disable
```

`set` replaces one mapping, `add` appends without deduplication, `clear` removes it; none changes the switch. `enable`/`disable` preserve mappings in `~/.team-agent/argv-routing.json`. `TEAM_AGENT_CLI_ARGV_ROUTING` overrides the switch: `1/true/on`, `0/false/off` (case-insensitive, trimmed); invalid values disable routing. Check `persisted_enabled`, `effective_enabled` and `override_status`.

Keys: `claude`, `codex`, `copilot`, `gemini_cli`, `grok`, `pi`, `agy`, `cursor`, `kiro`, `codex_app_server`, `claude_stream`, `grok_acp`, `cursor_acp`. Claude/Claude Code share `claude`; aliases `claude_code/claude-code` are accepted. Everything after the first `--`, including `--help`, `--json`, empty strings and `{workspace}`, is literal argv. No shell expansion. Do not route secrets or override framework-managed session/MCP/permission flags.

Routes apply to future launches of leaders and workers. Leaders and legacy workers receive literal arguments immediately after the executable. Contract workers skip managed flags, list the omissions in `route_ignored`, and receive the remaining route before the role’s `cli_args`, after managed options (before the final `stdio` or `acp` where applicable). Terminal aliases share their public key; structured workers have separate keys. Clear new keys before downgrading.

An `agy` leader or worker can select one `--agent NAME`. Team Agent reads `.agents/agents/NAME.md` in the project first, then `~/.gemini/config/agents/NAME.md`, and builds a private copy with the original tools and instructions. A worker’s role selection overrides the route. Leaders reject two selections. `--add-dir` can repeat; `--settings` is managed. Kiro does not support a custom worker `--agent`.

Mappings affect the next actual native spawn, not running/attached processes, dry-run or helper probes. Invalid enabled configuration refuses spawn; an emergency environment OFF avoids reading it, while `route disable` will not overwrite a broken file. Routing `--mode rpc` does not select a relay. Use `--cli-args` for a Pi RPC worker; a route containing `--mode` conflicts with nonempty Pi `--cli-args`.

## Observe, communicate and clean up

Use `team-agent status --json` (or `team status`) for the concise node projection and `doctor` for diagnosis; add `--detail` to JSON output for current `contract_seats` tool evidence. Use `<workspace>::<team>/<agent>` for an explicitly qualified logical recipient, or the in-team short name. Workers have exactly `send_message`, `report_result` and optional `get_team_status`; lifecycle stays on the authorized CLI. Read [nested teams](references/team-in-team.md) only when explicitly requested and [recovery](references/recovery-runbook.md) for incidents.

Finish with `team-agent stop --workspace . --team project-team --json` when authorized. Check the actual scoped residual report; exit0 alone is not proof of zero resources. Do not kill shared servers or touch sibling workspaces.

## Compatibility bridges, not the daily workflow

Use `team-agent start` for creation, adoption and activation; use `stop` and the corresponding `agent` operations for deliberate lifecycle changes. The older single-agent start spellings remain hidden compatibility aliases, not separate creation contracts or operational recipes.

The unified start aliases share defaults, session policy, no-op/refusal rules and receipts. Bare or explicit-path `restart` retains its preserve default; deliberate `team restart` defaults to auto. Do not assume unsupported provider capabilities or infer deployment from package metadata.
