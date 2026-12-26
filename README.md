**English** | [中文](https://github.com/Florious95/team-agent/blob/main/README.zh.md)

# Team Agent

> Use Claude Code the way you always do — now lead a whole team.

![demo](assets/demo-en.gif)

## What is this

Right now, when you use Claude Code (or Codex, or Copilot CLI), you have one pair of hands: while it writes the frontend, the backend waits; while it runs tests, you wait.

With Team Agent installed, it's still the same conversation window, but you can say:

> "This is too slow for one person. Build a team: one for backend, one for frontend, one for tests."

Then:

- New windows pop up, one per teammate, **all working in parallel**
- Teammates message each other directly (frontend asks backend for the API schema — no need to go through you)
- You only talk to the lead; the lead reports progress and only escalates when there's a real decision

No new dashboard or orchestration language: the Leader prepares team files from your approved plan. If you can chat with Claude, you can run a team.

## Install

```bash
npx @team-agent/installer@latest install
```

Then start like this (instead of typing `claude` / `codex` / `copilot` directly):

```bash
team-agent claude
```

For an Antigravity leader, run `team-agent agy` instead. Team Agent uses the `agy` command on your PATH.

## Scheduled leader reminders

```sh
team-agent schedule add --in 10m --text "Check progress"
team-agent schedule add --every 1h --text "Review status"
team-agent schedule list --json
team-agent schedule cancel sched_1
```

Use `--workspace PATH --team KEY` to select the leader. Durations are positive integers followed by `ms`, `s`, `m`, `h`, or `d`. Reminders share the existing coordinator timer and durable queue; there is no extra daemon. Delivery has coordinator-tick granularity. After a coordinator restart, an overdue recurring reminder fires once and resumes its interval without replaying missed occurrences. Cancellation stops future occurrences, not reminders already firing or queued for delivery. `list` shows active reminders.

## Everyday CLI: start, stop, restart

Check the selected binary with `team-agent start --help` and `team-agent team --help`. If these are missing, obtain an authorized supporting build; a version string alone is not a feature guarantee. Lifecycle commands run in the authorized native **Leader's tool context**, not an ordinary worker's pane.

**Start does not send a task.** For one teammate, define a standing role, then send a specific assignment. No files are required:

```sh
team-agent start reviewer --role "You are a code reviewer." --workspace . --team project-team
team-agent send reviewer "Review the change and report the main risk" --workspace . --team project-team
```

Wait for a reply after `send`, not after `start`. Use either `--role ROLE_DEFINITION` or trailing role text, not both. Either sets the agent’s standing instructions and overrides the body selected by `--role-file PATH`, not the `role` label in the front matter.

For a reusable team, the Leader prepares `TEAM.md` and `agents/*.md` once, recording the user's provider and boolean permission-bypass choices. For example:

```text
.team/current/
  TEAM.md
  agents/reviewer.md
```

With that complete source, operate on an explicit workspace/team:

```sh
team-agent start --from .team/current --workspace . --team project-team
team-agent start --workspace . --team project-team
team-agent send reviewer "Review the change and report the main risk" --workspace . --team project-team
team-agent inbox leader --workspace . --team project-team -n 3
team-agent stop reviewer --workspace . --team project-team
team-agent start reviewer --workspace . --team project-team
team-agent restart reviewer --workspace . --team project-team
team-agent stop --workspace . --team project-team --json
team-agent start --workspace . --team project-team
team-agent team restart --workspace . --team project-team --json
```

| Command | Intent and boundary |
|---|---|
| `start` | Create once from complete configuration; later activate the selected roster. Verified live/drift-free instances stay unchanged |
| `start AGENT` | Create without prewritten files, adopt an existing role, resume a stopped seat, or prove a live no-op. Receipts show the resolved declaration and defaulted fields |
| `stop [AGENT]` | Stop one agent or the selected team, retaining saved associations; team stop reports owned residuals |
| `restart AGENT` | Preflight, confirmed stop, then start that agent; no implicit role patches or reset |
| `team restart` | Deliberate team restart; preserve explicitly stopped seats |
| `models --provider NAME` | Lists up to 10 matches. For more, only the count and a `--search` hint are returned; refine your query for exact IDs |
| `team status` / `status` | Read the concise node projection; diagnose with `doctor` |
| `agent remove/reset/clone/fork` | Explicit operations with their original confirmation/capability gates; reset requires `--discard-session`, fork requires `--as NEW_ID` |

New agent/team restart defaults to `--session auto`: resume when proven, otherwise only an existing legal fresh fallback. **Auto is not a promise of preserved memory.** For strict recovery use `team-agent team restart --session preserve --workspace . --team project-team`; known unavailable continuation refuses before stopping. Unknown or partial outcomes are not permission to reset or retry blindly. `--dry-run` on start/restart has no lifecycle effects, and no eligible targets is a nonzero refusal.

A running seat with identical effective configuration is a no-op; changed configuration or `--session fresh` refuses until that seat is stopped. A stopped seat can change provider/model with `team-agent start AGENT --provider PROVIDER --model MODEL --session fresh`, retaining its logical identity and session history. `preserve` refuses provider changes; `auto` is only legal fallback, not consent to migration. No-op does not prove business readiness. Stop before applying worker changes. A queued send is not the reply. Verify actual results and, after final `stop`, empty scoped residual resources; never clean up sibling teams or shared servers. Team sources use `--from DIR`/explicit paths; `reviewer.v2` is an agent ID, and `agent restart ID` disambiguates a same-named directory. Native unsupported capabilities remain refusals; `--in-place` fork is not implemented.

Executed lifecycle commands report results directly in `steps[]`, not `steps[].receipt`. Empty optional lists are omitted. A successful start includes `task_note`; send work separately.

### Compatibility bridges

**Fixed in 0.7.4:** Team Agent checks which process owns a tmux pane, so reused pane IDs no longer block startup or messaging. New and restarted teammates can send messages on their first MCP connection. If MCP cannot verify the caller, it tells you why.

**New in 0.7.2:** Run `team-agent start` directly from your own live tmux pane, including a shell or Antigravity CLI. Team Agent checks the pane, process and current team records. You don't need to set or clear identity variables.

**Breaking in 0.7.1:** A successful single `send --json` normally returns only `ok`, `status` (`sent` or `stored`), `recipient` and `message_id`. Check `results` for batches. Request `--detail` when sending for the full receipt and retry key; never resend just to get details.

**Breaking in 0.7.0:** Replace the retired `--prompt` option with `--role` for standing instructions, or use `team-agent send` for tasks. Replace `leader-prompt` with `leader-role` and read `role` instead of `prompt` in `show --json`. Saved instructions still apply to new Leader launches only. Both retired spellings exit 2.

`add-agent`, `agent add`, and `start-agent` are hidden spelling aliases of `start AGENT`: they share resolution, defaults, session policy, safety checks and receipts. There is no separate strict-add workflow, and `--force` is not a start option. `shutdown` is retired; use `team-agent stop` to stop a team. Other legacy commands remain compatibility interfaces; old bare/explicit-path `restart` retains preserve, while `team restart` defaults to auto. See the [operation skill](skills/team-agent/SKILL.md) and [operator reference](skills/team-agent/references/team-agent-operator.md). `quick-start` was removed in 0.6.0; create teams with `team-agent start --from DIR`.

## What you can say

Team building and management is all natural language. Some real examples:

```
"Refactor this codebase into a monorepo and add test coverage. Build a team, show me the plan first."

"Add another person just for code review — every merge goes through them."

"The frontend role isn't working out. Reset it and try a different approach."

"Wrap it up for today."              ← Team closes, state saved

(next day)
"Continue yesterday's refactor team." ← Same people, same memory, pick up where they left off
```

Teammates aren't limited to coding roles. People have used it for multi-round paper reviews (reviewers critique each other then reach consensus), multi-role brainstorming, even having 5 agents play four rounds of Werewolf autonomously. If you can describe the division of labor, the lead can build the team.

## Teammates can come from different CLIs

The lead and each teammate independently choose which CLI to use:

|          | Claude Code | Codex CLI | Copilot CLI | Antigravity (`agy`) |
| -------- | :--: | :--: | :--: | :--: |
| Lead     | ✓ | ✓ | ✓ | ✓ |
| Teammate | ✓ | ✓ | ✓ | ✓ |

In other words: let Claude be the lead for planning and review, let Codex teammates handle bulk implementation. Mix and match whatever subscriptions you have.

### Additional worker arguments

Every worker provider except `fake` accepts a list of literal strings in role front matter, for example `cli_args: ["--add-dir", "shared notes"]` for Claude. A named start replaces the entire list with `--cli-args JSON`; omit it to keep the list, or use `[]` to clear it. Stop the worker before changing arguments. Unknown flags go to the provider; use Team Agent’s `--model`, `--effort` and `--bypass` options instead of overriding managed flags. Never put secrets in arguments: they appear in role files, state and launch logs.

```sh
team-agent start reviewer --provider claude --cli-args '["--add-dir","shared notes"]'
```

An `agy` leader or worker can select one `--agent NAME`. Team Agent reads `.agents/agents/NAME.md` in the project first, then `~/.gemini/config/agents/NAME.md`, and builds a private copy with the original tools and instructions. A worker’s role selection overrides the route. Leaders reject two selections. `--add-dir` can repeat; `--settings` is managed. Kiro does not support a custom worker `--agent`.

## Native CLI argv routing (opt-in)

Configure literal startup arguments globally, separately for each provider, from any directory:

```sh
team-agent route set pi -- --mode rpc
team-agent route enable
team-agent route status --json
team-agent route show pi --json
team-agent route add pi -- --verbose
team-agent route clear pi
team-agent route disable
```

The default is OFF. `~/.team-agent/argv-routing.json` stores the switch and mappings;
`TEAM_AGENT_CLI_ARGV_ROUTING=1|true|on` or `0|false|off` overrides the persisted switch
(case-insensitive, surrounding whitespace accepted). Invalid overrides safely disable routing.
`enable`/`disable` preserve mappings; `set` replaces, `add` appends, and `clear` removes one mapping.
Commands report both persisted and effective states, including an active environment override.

Provider keys: `claude`, `codex`, `copilot`, `gemini_cli`, `grok`, `pi`, `agy`, `cursor`, `kiro`, `codex_app_server`, `claude_stream`, `grok_acp`, `cursor_acp`.
Claude/Claude Code share one mapping; `claude_code`/`claude-code` are accepted aliases.
Everything after the first `--` is literal argv data, including `--help`, `--json`, empty strings
and `{workspace}`; no shell expansion is performed. Do not route secrets.

Routes apply to future launches of leaders and workers. Leaders and legacy workers receive literal arguments immediately after the executable. Contract workers skip managed flags, list the omissions in `route_ignored`, and receive the remaining route before the role’s `cli_args`, after managed options (before the final `stdio` or `acp` where applicable). Terminal aliases share their public key; structured workers have separate keys. Clear new keys before downgrading.

Only the next actual native Leader/worker launch uses the current mapping, including restart,
start/reset/add/clone, Pi new-seat fork and remove rollback. Running/attached processes, dry runs,
model/version/auth probes and other helper processes are unchanged. Enabled invalid configuration
fails before native spawn; `TEAM_AGENT_CLI_ARGV_ROUTING=off` is an emergency override, not a file repair.
Pi `--mode rpc` is passed through as startup argv; it does **not** create an RPC host or change Team Agent's transport.

## FAQ

**What do I need?**
macOS or Linux (including WSL), at least one CLI from the table above, and tmux (`team-agent claude` handles tmux automatically — you don't need to know tmux).

**Do I have to watch the teammate windows?**
No. The windows are there if you want to glance at them. All reports come back to the lead's conversation.

**Will the team die if I close the terminal?**
No. The team keeps running in the background. Reopen your conversation and pick up where you left off.

**How is this different from Claude Code's built-in subagents?**
Subagents are one-shot, fire-and-forget, and can't talk to each other. Team Agent teammates are persistent roles: they have their own memory, can message each other, and are still there tomorrow.

## Status

`team-agent status` prints one concise row per registered node with nine fields:
`name`, `provider`, `model`, `effort`, `runtime_status`, `activity`, `health`, `session_name`, and `tmux_command`.
`model` and `effort` are the last accepted launch settings, or `null` when unspecified;
pending role-file edits and provider defaults are not inferred.
`--json` exposes the same projection as structured JSON. Missing or conflicting runtime evidence is
reported as `unknown`; a non-null `tmux_command` is safe to copy for the observed socket,
session, window, and pane. `--summary` and `--detail` keep node fields unchanged.
Only `--detail --json` adds `contract_seats` with current tool evidence. The accepted nodeprobe pairing and
operator-trusted capability receipt are documented in
[`docs/status-nodeprobe.md`](docs/status-nodeprobe.md).

**Beta.** Used daily in real projects. Rough edges possible in uncommon configurations. Issues and PRs welcome.

## License

AGPL-3.0-or-later. Commercial licensing available on request.
