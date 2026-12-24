# Changelog

## [Unreleased]

- Register SSH hosts with `node add`, `node list` and `node remove`. Use `--node NAME` to run team operations remotely and read mailbox-led team replies with the returned `reply_command`.

- `send --task ID` opens a task before live submission. `report_result` closes it when the result is stored and asks for an ID if several tasks are open. Use `--report-status done,failed` to limit accepted statuses.

- Programs can resume a read-only inbox stream with `inbox AGENT --after CURSOR --json` and wait up to an hour for new messages with `--wait SECONDS`. Ordinary inbox reads are unchanged.

## [0.7.4]

- Verify teammates and leaders by process ancestry and birth identity. An unrelated record no longer blocks startup or messaging when tmux reuses a pane ID, even after an unexpected shutdown.
- Register teammates before starting their providers so MCP tools can send messages on the first connection, including after adding or restarting teammates.
- Explain why MCP could not verify the caller in the startup event and in rejected sends and reports.

## [0.7.3]

- Fix team creation and teammate messaging via CLI and MCP when tmux reuses the pane ID of a stopped teammate from a shut-down team.

## [0.7.2]

- Start a team directly from a verified tmux pane, including an external CLI or shell.
- Bind leader, teammate and MCP calls to the live process and current team records instead of inherited identity and permission variables.

## [0.7.1]

- **Breaking — CLI receipts:** `send` summarizes each delivery. Use `--detail` at send time for the full receipt. Read executed lifecycle outcomes directly from `steps[]`, not `steps[].receipt`.
- **Breaking — observation:** Use `status --detail --json` for `contract_seats`. Inbox messages omit storage metadata. Polling guidance moves to command help. Shared JSON output is compact.
- **Breaking — models:** Above ten filtered matches, read `match_count` and narrow with `--search` instead of expecting catalog rows.

## [0.7.0]

- **Breaking — agent roles:** Replace `--prompt` with `--role` on single-agent starts and their aliases. Start defines a standing role without sending a task. Run `team-agent start reviewer --role "You are a code reviewer."`, then `team-agent send reviewer "Review this change."`.
- **Breaking — Leader roles:** Replace `leader-prompt` with `leader-role`. Read `role` instead of `prompt` in `show --json`. Stored instructions are unchanged and apply only to new Leader launches. Both retired spellings now exit 2 with migration guidance.

## [0.6.0]

- **Breaking — retired CLI:** `quick-start` has been removed. Create teams with `team-agent start --from TEAMDIR [--workspace WS] [--team TEAM]`; the team name comes from TEAM.md `name:`. `--yes`, `--name` and `--backend` have no replacement. `team-agent quick-start` now exits 2 with that guidance and has no effects.
- **Architecture cleanup:** retire the legacy SQLite/transport seams, coordinator tick engine, pre-unified lifecycles, and unused kernel prototypes across the three excision stages.
- **Messaging and terminal safety:** add guarded `send --bare`, preserve cross-socket ownership boundaries, and retain accurate sender roles and origins without unnecessary pane probes.
- **Startup and recovery:** reuse Cursor startup discovery, retain timeout evidence, and recover durable team authority and native sessions after host reboots or workspace relocation.
- **Process ownership:** fence recovery and shutdown against PID reuse, preserve carrier topology, and avoid terminating unrelated or unverified processes.
- **Test isolation:** bound fixture process lifetimes and reap owned tmux roots, including the shutdown and lifecycle regression suites.
- **Release packaging:** align the installer and all three platform packages at 0.6.0. Stop legacy callers before switching a live workspace to the new runtime.
- **Explicit-stop persistence:** team start preserves explicitly stopped seats instead of resurrecting them. Use `team-agent start <agent>` to wake an individual stopped seat.
- **Diagnostics:** doctor no longer runs HTTP profile smoke checks; its foreground L1–L6 probes stay scoped to the selected team.
- **Authorized workspace trust (`1db4e8fa`, default policy):** Claude workers: when Team Agent launches or restarts a Claude worker it confirms Claude's folder-trust dialog for the leader-authorized worker directory, selecting 'Yes, I trust this folder' even when the dialog defaults to 'No, exit'; the worker's permission mode is unchanged. Codex workers get trust for their exact working directory for that invocation only, without changing your saved trust list. Your own leader pane is confirmed only when Yes is already selected; a 'No, exit' default is left for you to answer. Message delivery never answers trust prompts.

## [0.5.129]

- **Active doctor:** six foreground scope, host/image, seat, storage, dispatch-dry-run and leader-return probes replace the default inventory dump. Storage and leader checks remain independent of worker failures. Human output is bounded, JSON is compact, and unverifiable helper images remain warnings—not proof of a message round trip.
- **Unicode team scopes:** inbox and seat paths use injective UTF-8 escaping while records retain verbatim names. Default sends recover a sole team despite a stale selector, but refuse genuine ambiguity. Storage errors are no longer masked by unrelated agent-name diagnostics.

- **Reliable local leader delivery:** live registered leader panes no longer require a nonce. Socket-qualified sender/active-worker collisions remain blocked. Claims refresh background/shell-wrapped leaders, and start/restart/reset operations renew usable leader routing automatically without forced takeover or inbox replay.

- **Restart binding guidance:** successful worker restarts report `restarted_binding_pending` with exit 0 if automatic leader recovery cannot complete. Preserve the actual refusal and scoped recovery guidance in both CLI surfaces and doctor; worker/admission/ownership failures remain nonzero.

- **Leader identity routing:** leader delivery and locate reject socket-qualified active-worker collisions; delivery also rejects the sender's own pane. Nonces remain optional compatibility metadata. Claim selects the caller's actual tmux socket, and shutdown no longer protects a stale leader anchor positively identified as a current worker, including sibling bindings older than that worker's spawn or lacking both a nonce and binding time; real leaders, unknown identities and ownership gates remain protected.
- **Space Station runtime:** shared durable messaging, per-seat lifecycle fences, on-demand agenda jobs, and file-projection authority replace the resident coordination path. Legacy SQLite import remains available for migration.
- **Legacy upgrade safety:** read both historical inbox layouts without crossing team scope; current lifecycle, send, migration, and status commands retire positively identified legacy coordinators. Explicit orphan diagnostics inspect surviving daemons without stopping them. Reused/unowned PIDs never block commands or receive signals; status preserves their stale metadata, while mutating commands may remove it.
- **Upgrade operating rule:** do not operate the same workspace concurrently with legacy (<0.5.129) and 0.5.129 CLI versions; competing legacy launches can cause daemon flapping. Quiesce legacy commands before cutover.
- **Migration and receipts:** workspaces without native contract authority receive an explicit idempotent no-op; existing incomplete authority is retained rather than reset. Quick-start no longer claims a coordinator was started.
- **Messaging contracts:** retain single-target refusal envelopes, scoped spelling suggestions and human recovery guidance; batch diagnostics are additive. In-workspace unknown names use `name_not_resolvable`; `team_key_not_found` is reserved for explicitly workspace-qualified targets. Reserve C23 `PeerNotInScope` for cross-scope targets. CLI/MCP fanout resolves and deduplicates all targets before any effect, then isolates per-recipient execution failures. Broadcast excludes only the originating seat in its actual workspace/team; qualified sender identities are preserved.
- **Native-address safety:** native provider leaf IDs never fall back to snapshot panes. Missing native authority produces typed diagnostics and migration/restart guidance rather than raw filesystem errors.
- **Lifecycle intent:** starting a stopped seat recompiles its current role policy and replaces an interrupted-start orphan through the existing owned stop/drain path; starting a live seat remains a no-op. Concurrent lifecycle publications preserve other seats' captured sessions and pending reservations.
- **Release packaging:** align installer/platform versions, remove committed executable artifacts, ship installer assets rather than incomplete Rust sources, and test every publication platform before publishing.
- **Known upgrade/diagnostic limits:** some native seats remain below `Ready` and refuse restart (use explicit `stop-agent`/`start-agent`, respecting session-preservation checks). Doctor requires verifiable live/native endpoint evidence and does not repair seats automatically.
- **Known delivery/UI limits:** unexpected worker exits are not automatically announced to the leader. Distinct reports with identical summaries may deduplicate; use unique summary nonces. Complete Claude numbered trust prompts manually before dispatch; the station guard does not yet recognize that menu.
- **Reminder lifetime:** stopping a team does not cancel its pending reminders. Its agenda can remain active until those reminders fire or are explicitly cancelled.

## [0.5.128]

- **Claude and Pi legacy runtimes restored (#399):** reverts the Claude and Pi contract adaptations (#377, #378), the Claude delivery/status live-turn change (#379, #380), and the legacy Claude/Pi excision (#388). `claude`, `claude_code`, `claude-code` and `pi` worker seats use the legacy runtimes again instead of being forced onto `claude_tui` / `pi_tui` or refused as legacy seats. Codex and Grok stay on the 0.5.127 contract leaves. Leader launches are unchanged.
- **Release metadata:** align the eight standard version/changelog files at 0.5.128. Installing a published package does not automatically replace a running team's binary.

## [0.5.127]

- **Legacy Codex and Grok worker runtimes removed (#393, #396):** Codex and Grok workers run only on the unified contract leaves `codex_tui` and `grok_build`, which launch the public PATH command (`codex`, `grok`; user wrappers run). `codex`, `codex_cli`, `codex-cli` and `grok` select their leaf in role files, `add-agent --provider` and `team-agent models` without opt-in. A pre-upgrade Codex or Grok worker seat is refused before any side effect with "legacy <p> seat has no runtime in this release"; stop or remove it, then add it again. Leader launches (`team-agent codex`, `team-agent grok`) are unchanged.
- **Codex tool search `invalid number` (#394, #395, #396):** Codex 0.164.0 defers MCP tools behind its built-in `tool_search`, whose float `limit` failed to parse with "invalid number" before any search ran. The owned team MCP server is now launched with `omit_tools_from=["deferred"]` as a per-invocation override, so the team tools stay directly callable. The user's model catalog and global config are not changed.
- **Start / add-agent deadlock on retired seats (#391, #392, #396):** after `remove-agent`, `start <id>` re-admits the retired seat from its left-behind role file instead of refusing with a nonexistent "explicit recovery/add" command. `add-agent --force` re-adopts that role file (CLI values override its frontmatter, its body is kept); without `--force` the refusal names `--role-file` and `--force`. Team start still skips retired seats.
- **Contract-native remove-agent and reset-agent (#396):** both commands now run on Pi, Claude, Codex, Grok and Cursor contract seats instead of failing with `contract_capability_unverified`. Neither touches a working seat: a working, quarantined or unverified seat is refused with a stop or wait hint. A retired seat identity is never resumed; a later start of the same ID is a fresh generation.
- **Codex catalog slugs (#396):** the Codex model catalog accepts namespaced and tagged slugs containing `/`, `@` or `:` (for example `group/grok4.7`) instead of rejecting the whole catalog.
- **Codex non-bypass workers (#396):** a Codex worker with `bypass: false` launches with `--sandbox workspace-write`, so `--add-dir` for the project root is admitted instead of exiting at spawn. Approvals keep the user's native policy; the bypass path is unchanged.
- **Release metadata:** align the eight standard version/changelog files at 0.5.127. Installing a published package does not automatically replace a running team's binary.

## [0.5.126]

- **Legacy Claude Code and Pi worker runtimes removed (#388):** Claude Code and Pi workers run only on the unified contract leaves `claude_tui` and `pi_tui`, which launch the public PATH command (user wrappers run). A pre-upgrade `claude`, `claude_code`, `claude-code` or `pi` worker seat is refused before any side effect with "legacy <p> seat has no runtime in this release"; stop or remove it, then add it again. Leader launches (`team-agent claude`, `team-agent pi`) are unchanged.
- **Public names select the leaf (#388):** `claude`, `claude_code`, `claude-code` and `pi` select `claude_tui` and `pi_tui` in role files, `add-agent --provider` and `team-agent models` without a `_tui` suffix or `contract_runtime: true`; an omitted provider is still the default Pi. `add-agent` records the public name. Claude and Pi workers need an exact catalog model (`team-agent models --provider claude|pi`).
- **Native single-command seat fork (#386, #387):** `fork-agent <seat> --as <new>` forks a Claude Code, Pi or Codex contract seat into a distinct new seat through one framework pipeline, using each CLI's native fork (`claude --resume … --fork-session`, `pi --fork`, `codex fork`). Claude forks reach a ready composer without the stale-resume modal. Cursor has no native fork and refuses.
- **Legacy code reference:** the removed implementations stay in git history. Read them at the parent of the #388 merge, for example `git show 5f3a08d8^:crates/team-agent/src/provider/adapters/claude.rs`, or at tag `v0.5.125`.
- **Release metadata:** align the eight standard version/changelog files at 0.5.126. Installing a published package does not automatically replace a running team's binary.

## [0.5.125]

- **Unified contract framework:** Codex (`codex_tui`, #374), Pi (`pi_tui`, #378) and Claude Code (`claude_tui`, #377) run as contract-native workers beside Cursor. Each launches its public PATH command (user wrappers run) with an owned per-generation MCP server. A bare `codex`/`pi` role selects its leaf only with `contract_runtime: true`; legacy `codex`, `pi`, `claude` and `claude_code` seats keep their runtime.
- **Cursor on the contract leaf only (#381, #382):** the legacy `cursor_agent` engine, which launched bare `agent` without `--approve-mcps` and parked every message on `mcp_handshake_missing`, is removed. `cursor`, `cursor-agent`, `agent` and `cursor_agent` all select the `cursor` leaf in role files, `--provider` and `team-agent models`; it runs `cursor-agent` with an owned `.cursor/mcp.json`. A pre-upgrade `cursor_agent` seat can only be stopped or removed, then added again.
- **Dynamic contract add-agent (#382):** `add-agent` (and `start AGENT` / `agent add` for a new seat) admits contract roles, with a default role body when `--prompt` is omitted. A stopped seat's closed pane no longer fences a new seat on a restarted shared tmux server, and a refused add rolls back without leaving a native process behind.
- **Claude delivery and status (#379, #380):** Claude's echoed turn above the composer no longer reads as an unconsumed draft, so a delivered message is not reported `send_unverified_exhausted`. `status` and the coordinator read Claude's live session registry (busy, waiting or idle) instead of the pane command.
- **MCP handshake self-healing (#372, #373):** each MCP server publishes its own handshake receipt, so a foreign server can no longer clobber a seat's slot. A handshake wait is bounded at 300s, then the message parks as `queued_until_start` with one leader notice and resumes when a fresh receipt arrives.
- **Release metadata:** align the eight standard version/changelog files at 0.5.125. Installing a published package does not automatically replace a running team's binary.

## [0.5.124]

- **Current-shell install (#359):** when `~/.local/bin` is not on the installing shell's PATH, print the exact `export` and `rehash` commands plus the absolute binary. Also write the PATH marker to both `~/.zprofile` and `~/.zshrc`.
- **Quiet fresh Pi session (#361):** do not pass a preassigned `--session-id` on a fresh Pi launch. Pi creates the session itself, and capture reads the id from the session header.
- **Grok second Enter (#363):** press a second Enter only when the queue footer is `Queued · Enter to send now` or `Enter:send now`, or when the owned folded capsule is still in the composer. Do not press it on an empty busy composer.
- **Public PATH launch (#364):** launch providers through their public PATH command instead of a hardcoded deep image path.
- **Version-named Claude panes (#367):** recognize native Claude panes whose command name includes the version in canonical lifecycle checks.
- **Release metadata:** align the eight standard version/changelog files at 0.5.124. Installing a published package does not automatically replace a running team's binary.

## [0.5.123]

- **Shared workspace session:** start on the workspace-derived tmux socket instead of a private `tac-<hash>` server. A repeated start reuses the live process. Read-only `doctor` does not rebuild a deleted derived spec; the next non-dry-run `start` restores that metadata under the lifecycle lock without replacing a verified live seat.
- **Installer without startup gates:** a fresh install does not run doctor, does not fail when MCP is absent, and does not emit path-shadow noise. A PATH that does not yet see `team-agent` gets the new-terminal hint instead of a false install failure.
- **Native teammate names:** do not force teammate window titles. A Grok seat presents the public command `grok`, not `grok-native`. Doctor accepts a recorded live pane id and does not require the window title to equal the agent id.
- **Same-volume public name:** the `grok` hard link is created on the image volume. System `/tmp` is used only when it shares that volume; otherwise the link is created beside the image. Caller `TMPDIR` is not used.
- **Release metadata:** align the eight standard version/changelog files at 0.5.123. Installing a published package does not automatically replace a running team's binary.

## [0.5.122]

- **Dynamic-seat MCP configuration (Issue #345):** carry the actual generated MCP configuration through single-seat startup and team respawn, and persist it with the existing lifecycle state commit. Dynamic Cursor seats no longer lose their required configuration metadata.
- **Fail-closed worker readiness:** decide whether the Provider requires an MCP handshake before treating configuration as optional. Missing or invalid required configuration defers delivery without input or attempt consumption; non-MCP Providers retain their declared behavior.
- **Regression and native evidence:** add dynamic-start, stopped-wakeup, preserved-session and zero-effect admission regressions; align positive delivery fixtures with real handshake prerequisites. A fresh dynamic Cursor first task consumed the correct native tool directory on its first query, then called send_message/report_result directly with natural Leader receipts and zero-residual scoped cleanup. This is finite validation, not a guarantee for all unguided discovery strategies or all Provider/model combinations.
- **Release metadata:** align the eight standard version/changelog files at 0.5.122. Installing a published package does not automatically replace a running team's binary.

## [0.5.121]

- **Native Cursor MCP isolation (Issue #342):** launch legacy Cursor seats with an owned, non-Git primary project root and preserve project access through `--add-dir`; keep the recorded native spawn cwd and strict workspace/team/seat admission aligned across start and restart. Stale parent-repository MCP configuration is not adopted.
- **MCP handshake before first input:** require fresh, identity-bound initialize/tools-list response receipts before injecting a Cursor task. Successful process startup or a written configuration alone is not tool readiness; stale or missing handshake evidence defers input safely.
- **Lifecycle shutdown convergence:** align the CLI coordinator wait with its graceful shutdown budget; retain scoped zero-residual verification and add a bounded server-death fence to the controlled `shut_004` fixture rather than weakening production cleanup assertions.
- **Finite native validation:** exact-source dual-platform regression gates passed; fresh Cursor and Grok Build 1.0.62 journeys completed hello, 5535, same-session restart recalls and scoped cleanup. Full-window native histories showed direct Team MCP calls without source searches, scripts or hand-written RPC, with independently confirmed natural Leader receipts. This is not a claim of all-provider/model coverage or seamless live executable upgrades.
- **Release metadata:** align the Rust workspace/lockfile, installer, three platform packages and official publishing workflow at 0.5.121. This release branch changes only the eight standard version/changelog files; publication does not replace running teams automatically.

## [0.5.120]

- **Strict CLI safety (Issue #334):** reject unknown options, excess operands, missing values and removed `start-agent --force`; parse `--key=value` consistently, refuse nonexistent explicit workspaces, reject ambiguous bare restart operands and require an explicit `attach-leader` provider. Native payloads after `--` remain untouched.
- **Intuitive lifecycle commands:** add `start`, `stop`, `restart <agent>`, `team` and `agent` surfaces with a thin intent layer. Start handles initial formation, proven-live no-ops, stopped-seat wakeup and role-only additions; restart preflights session backing before stop, with `auto` on new surfaces and the legacy bare restart's `preserve` default retained.
- **Public journey alignment:** synchronize CLI help/next actions, Skills, operator references, README and packaged mirrors; legacy lifecycle commands remain compatibility bridges and coverage gaps remain honestly declared.
- **Lifecycle and diagnostic hardening (Issues #336–#338):** accept raw TAB or literal backslash-t pane-listing separators; require live caller evidence before fresh worker/coordinator effects and preserve honest partial-effect receipts; explain uncertain status/doctor observations with scoped recovery guidance instead of treating unknown as dead.
- **Release scope:** metadata-only version alignment to 0.5.120 after PRs #335/#339. Exact-source dual-platform automated gates passed (Linux workspace 3,695 passed/0 failed executions; selected macOS root/CLI groups and excluded contract 299 passed/0 failed). Existing ignored tests remain ignored; overlapping groups are not a unique test total, and these counts do not assert an unrestricted native provider/model matrix.

## [0.5.119]

- **No delivery from a pending draft:** separate token visibility from input consumption. A token still present in the current composer prevents duplicate paste but never establishes delivery; a known native unknown surface remains unverified even when the submit command succeeds.
- **Independent delayed Enter watchdog:** atomically register a 90-second safety-net job for every submitted-unverified transition, without coupling registration to the native-input state machine or optional paste proof. A single rescue Enter still requires the original message/owner/carrier identity, exclusive input lock, stable non-busy residue and current authority; missing proof refuses safely, and uncertain effects are never replayed.
- **Cursor multiline consumption:** unify footer-bounded inline and standalone-arrow expanded composers in the Cursor leaf. Message/attempt/session-bound Seen-to-Gone receipts require confirmed submit, an empty current composer and unique new transcript evidence; preserve folded-paste fencing and the single-Enter policy.
- **Validation and release scope:** official dual-platform CI passed (Ubuntu workspace 3,608 passed; macOS root packs 143/46/211/2/7 passed, excluded contract 299 passed; all zero failures, overlapping packs not summed), with independent contract Clippy/format checks. The candidate was exercised in the main team before release authorization. This does not claim a complete native four-state, provider/model or rescue matrix.

## [0.5.118]

- **Adaptive ambient pane recovery (Issue #326):** isolate an inherited foreign or unavailable tmux pane into a workspace-owned managed Leader launch instead of blocking ordinary startup. Explicit external, attach and nested-attach intent retains strict pane/workspace/terminal authority checks; unrelated panes are not adopted or rewritten.
- **Cursor follow-up and multiline submission (Issue #328):** recognize clean current `Add a follow-up` composers after startup banners leave the viewport, including expanded multiline input with a standalone arrow and folded-paste surfaces. Keep historical transcript blocks separate from the current editable area so follow-up messages can reach their normal Enter submission path.
- **Restore unconditional v0.5.113 input (Issue #321, PR #331):** remove the regressive pre-paste idle admission from legacy message delivery. Restore unconditional native paste-and-submit behavior instead of repeatedly deferring messages while waiting for an idle composer.
- **Release metadata:** align the Rust workspace/lockfile, installer, three platform packages and official publishing workflow at 0.5.118. The tag workflow retains full workspace verification and three-platform build/publish gates; candidate compilation and metadata preparation alone do not establish real-machine acceptance or unrestricted scenario coverage.

## [0.5.117]

- **Reliable multiline submission (Issue #321, PR #323):** legacy Pi and Cursor Agent sends now require a known empty composer, stable owned-paste evidence and one logical Enter. Exact owner/carrier/birth/nonce binding, cooperative input locking and message-bound tmux buffers prevent cross-pane or stale-owner writes; uncertain effects never cause repaste or blind extra keys.
- **Owned delayed Enter rescue:** atomically schedule a one-shot 90–120s rescue for proven submitted-unverified input, with current ownership, non-busy composer and residue checks. Null, historical, changed or foreign paste evidence is refused rather than adopted.
- **Pi native surfaces:** distinguish the measured completed update-notice border from the idle editor; recognize Pi's native folded-paste markers and persist their owned Pasted-phase latch before stability waiting, so a later rescue retains valid evidence.
- **Bounded validation:** official two-platform CI passed (Ubuntu 3,564; macOS finite root 371; excluded contract 290; all zero failures, overlapping packs not summed). Independent real-machine R10 acceptance passed single 26-line/2,959-byte sends, input consumption, exact Worker ACK and same-task result delivery to the actual Native Pi Leader for Cursor Agent and Pi, including Pi's native pre-send update notice. This does not claim a full provider/model/busy-state or native rescue-branch matrix.

## [0.5.116]

- **Stopped-seat restart invariant (Issue #317, PR #318):** preserve explicitly stopped seats across team-wide restart in both legacy and contract paths. Explicit `start-agent` resumes the seat and authoritatively updates both state mirrors while clearing the stop fence; unrelated stale writers cannot revive it. Unexpectedly dead seats remain recoverable, and existing explicit reset semantics are unchanged.
- **Evidence-bounded Grok Build integration:** add isolated canonical `grok_build` without absorbing legacy `grok`. Bind the approved public wrapper and actual native image, genuine session inspection/exact resume, owned startup trust consent and generation-unique Team MCP server, while honestly allowing ambient account tools. Fresh Grok/Cursor transport cwd is outside Git ancestry; project instruction routing does not claim unavailable Grok `--add-dir` or relative-cwd equivalence.
- **Lifecycle and physical delivery correctness:** restore prepared contract seats before reporting legacy restart failures; preserve actual failed-operation receipts before projection. Correlate resumed session modals and folded paste previews within their closed native frames, and condition raw tmux paste on measured command capability without weakening payload/attempt/baseline identity fences.
- **Owned shutdown closure:** remove only receipt/death-proven private or exact workspace socket nodes with fresh ownership/type/inode fences. Live, shared, replaced and unknown resources remain intact; cleanup uncertainty cannot become a successful contract close. No broad server-kill fallback.
- **Finite verification and release metadata:** the independently signed macOS Grok 1.0.52/Pi-Luna Round 12 exercises G1–G5 and Issue #317, including natural 5535 delivery to the correct Leader, three-generation session recovery, stopped-restart zero revival and two final zero-socket inventories. Formal finite CI covers root lifecycle filters plus the excluded contract crate (288 passed, zero failed); this is not unrestricted provider/platform/model coverage. Align eight standard release files at 0.5.116 and retain the official workspace verification and three-platform build/publish gates.

## [0.5.115]

- **Evidence-bounded Cursor integration (PR #314):** add the canonical `cursor` provider to the contract runtime and public model catalog without reclassifying legacy provider names. Bind the genuine launcher, bundled Node engine and program input, allocate native chat IDs, and materialize owned per-seat workspace/MCP configuration while retaining executable, cwd/inode, session and generation fences.
- **Cursor lifecycle and natural tool return:** route supported start, stop, exact-session resume/restart and scoped shutdown through the contract store and coordinator. Preserve immutable first-business prompts and prove individual Team tools from real invocation/response-write roundtrips, not a guessed terminal panel or a fabricated complete tool set. Unadmitted reset/Fork and unknown native capabilities remain explicit refusals.
- **Folded-input and Leader bootstrap correctness:** correlate Cursor's collapsed paste capsule to the owned immutable attempt and its baseline-new transcript transfer after confirmed Enter; bare Busy, disappearance or unrelated tool activity do not establish acceptance. Keep ambient Leader session names out of worker runtime state, and compare the receiver endpoint against the same caller-read transport used for pane observations without redirecting worker sockets.
- **Release metadata:** align the Rust workspace/lockfile, installer, three platform packages and official publishing workflow at 0.5.115. The formal tag workflow retains workspace verification and three-platform build/publish gates; candidate compilation and this version change do not alone establish unrestricted native scenario coverage.

## [0.5.114]

- **Official Kiro CLI integration (PR #308):** route Kiro Workers through the independent contract runtime and public `quick-start`, `status`, `send`, and scoped `shutdown` commands. Preserve complete instruction snapshots, per-instance native agent/MCP configuration, executable/session identity fences, durable message/result forwarding, and existing provider adapters. Unadmitted Leader, resume/Fork, mutable worker lifecycle, and blanket-trust requests remain explicit refusals; this is not a claim of unrestricted native scenario coverage.
- **Host-global supplemental Leader system prompt (Issue #309, PR #310):** add `team-agent leader-prompt show|set|append|clear` with strict literal/UTF-8 file inputs and private, locked atomic storage in `~/.team-agent/leader-prompt.txt`. Apply the configuration once to new Leaders only, never attached Leaders or Workers, while retaining provider core prompts. Pi, Claude, Grok, and Codex use their native prompt carriers; configured Cursor/Copilot refuse unsupported injection. Framework launch diagnostics withhold prompt-bearing payloads without claiming redaction of arbitrary native business output.
- **Release metadata:** align the Rust workspace/lockfile, installer, three platform packages and official publishing workflow at 0.5.114. The formal tag workflow retains workspace verification and three-platform build/publish gates; this version-preparation change does not itself establish new runtime acceptance or publish the packages.

## [0.5.113]

- **English-only CLI guidance and technical diagnostics (PR #302):** remove all remaining hardcoded Chinese runtime guidance from public help, templates, reminders, errors, addressing instructions and CSV status labels. Restore consistent English without altering Unicode user input, UTF-8 regression fixtures or source comments; the minimal public team template now uses the default `current` identity.
- **First native-Leader team creation:** recognize a coherent attached Leader-only registration as bootstrap rather than an already initialized worker runtime. Accept the native launcher's empty `tasks: []` and legacy empty objects, while refusing nonempty history, null/unknown values, stopped, partial, malformed or ambiguous runtime. Retain the existing identity preflight and owner gate before effects, preserving canonical owner, receiver, epoch and topology without takeover or persisted-state deletion.
- **Break the diagnostic black box:** preserve complete typed quick-start refusals in human and JSON output, including actual status, reason, blockers, actions and relevant paths. Keep pending worker tool verification distinct from successful readiness, refuse negative coordinator startup reports, and retain complete doctor/diagnose and send refusal details without exposing private message bodies.
- **Native invocation and socket correctness:** restore the launcher's PATH at managed provider invocation after login-shell setup. Compare workspace short socket names and native absolute receiver paths through complete physical-path resolution, not raw string equality or basename matching; preserve pane, provider, epoch, UUID and workspace safety checks and reject same-named sockets in foreign roots.
- **Finite regression and real-machine acceptance:** exact-source Grok Bot verification passed all **2,306 library tests** with 0 failures (91 ignored), plus all three focused socket regressions. The official macOS arm64 candidate completed genuine Pi/GPT-6-Luna subscription startup, real Team DB/coordinator/worker creation, natural arithmetic reply **9065**, and scoped shutdown with **zero reported owned-file/process/session residuals**. The independent case-local report-generation item remained failed, UI/launcher-exit evidence unknown, and `ultra`/max comparison not run; this is not unrestricted full-task, all-provider or all-scenario coverage.
- **Release metadata:** align the Rust workspace/lockfile, installer, three platform packages and official publishing workflow at 0.5.113. Product bytes derive from the accepted PR #302 delivery; the formal tag workflow supplies the full workspace verification and three-platform build/publish gates.

## [0.5.112]

- **Comprehensive CLI excision (Issue #289, PR #290):** synthesize two independent advanced-model worktree implementations (Astra and Opus) into the accepted final delivery. Remove all ten deprecated command closures: `e2e`, `allow-peer-talk`, `results`, `validate`, `identity`, `sessions`, `watch`, `peek`, `wait-ready`, and `preflight`, including their dispatch, help, suggestion routes, obsolete harnesses, and test stubs; no compatibility shells remain.
- **Measured slimming:** net removal of 5,541 lines of source and tests, reducing the macOS arm64 binary by approximately 500 KB. Retire the unused `peer_allowlist` from fresh/managed schemas while preserving legacy tables and rows without changing schema V5.
- **Protected runtime paths:** retain `coordinator`, `install-skill`, and `attach-app-server-leader`; preserve FIFO `wait`, real Cargo E2E, compiler/spec validation, identity/lease derivation, doctor HTTP profile smoke, and the shared readiness calculation still used by `status`.
- **Finite verification and acceptance:** Grok Bot scoped regression verification completed 1,051 tests with 0 failures (36 ignored). The latest macOS candidate passed real-subscription team lifecycle and arithmetic acceptance, including the expected answer **19788**, followed by scoped shutdown with **zero residuals**. Independent audit accepted the final delivery; these receipts cover the exercised scenarios, not an unrestricted all-platform/all-scenario guarantee.
- **Release metadata:** align the Rust workspace/lockfile, installer, three platform packages, and official publishing workflow at 0.5.112. The formal tag workflow supplies the full Rust test and three-platform build/publish gates.

## [0.5.111]

- **Human-first CLI (Issue #286, PR #287):** separate the 30 public human commands from 12 retained machine/compatibility entries. Human guidance uses plain teammate names with explicit `--workspace`/`--team`, rather than physical terminal identifiers, fully qualified addressing jargon, or obsolete routing switches. Existing machine JSON fields and compatibility parsing remain available.
- **Complete, actionable help:** every public command has a description, copyable examples, and a next action. Bare commands and missing inputs provide safe, non-mutating guidance instead of an opaque error. Empty-directory onboarding generates templates in place; role/provider/permission choices remain explicit rather than guessed.
- **Recoverable addressing errors:** preserve the user's original spelling and concrete JSON error/action, retain the existing scope-safe candidate order, and show a quoted short-name send example plus navigation to the actual project's status. Cross-workspace inputs keep the resolved target scope; no candidate is silently selected, no private task body is echoed, and refusal remains non-successful. Control characters are escaped and existing redaction remains enabled.
- **Truthful lifecycle and discovery guidance:** stale leaders no longer expose misleading Human send navigation. Remove the unsupported `start-agent --force` claim; explain reset's saved-session clearing/restart behavior and paused-agent exception; warn that takeover can act without `--confirm` when a usable team terminal exists, and provide explicitly authorized, team-scoped examples.
- **Validation and delivery:** the accepted CLI candidate completed the finite Grok 14/14-unit verification portfolio and real-machine Luna blind CLI scenarios, including empty-project onboarding, safe bare-command help, concrete correction guidance, and privacy/isolation controls. These receipts describe the tested portfolio, not an unrestricted all-scenario guarantee. Formatting is scoped to the changed CLI presentation files, preserving unrelated historical source.
- **Release metadata:** align the Rust workspace/lockfile, installer, three platform packages, and official publishing workflow at 0.5.111. Product source is the accepted main delivery; the formal tag workflow supplies the full Rust test and three-platform package gates.

## [0.5.110]

- **Global native CLI argv routing (Issue #283, PR #284):** add opt-in, provider-isolated startup arguments in `~/.team-agent/argv-routing.json`. Default OFF; `TEAM_AGENT_CLI_ARGV_ROUTING` overrides the persisted switch. Claude/Claude Code share a mapping, Cursor aliases resolve to `cursor_agent`, and unmapped providers retain their original argv.
- **Route management CLI:** add `route status`, `enable`, `disable`, `show`, `set`, `add`, and `clear`, usable without a workspace or provider login. The first `--` ends control parsing; subsequent tokens are stored literally, including empty strings, `--help`, `--json`, and `--no-display`. Results distinguish persisted/effective state and environment overrides; route success, help, and errors do not create cwd `.team` state.
- **Leader and lifecycle integration:** insert routed tokens once, immediately after the native executable and before its original argument tail. Apply after Pi materialization and existing placeholder/MCP/profile preparation across actual Leader launches, cold/library launches, start/reset/add/clone, new-seat Pi fork, full-team restart, and remove rollback. Running/attached processes, dry runs, probes, helpers, authentication, session ownership, and transport semantics remain unchanged. Pi `--mode rpc` is startup argv, not an RPC-host implementation.
- **Configuration safety:** reject invalid schemas, unknown/duplicate keys, non-string tokens, and NUL; preserve literal token order without shell expansion. Use a stable write lock and private, atomically replaced files. Explicit OFF/invalid overrides do not read configuration; enabled invalid configuration fails before native spawn rather than silently falling back.
- **Finite verification:** Grok Bot targeted routing/regression validation executed **73 PASS / 0 FAILED** (one child helper ignored). macOS real-subscription Pi/GPT-6-Luna acceptance verified text-mode startup, natural business replies, stop/start resume with retained context, discard-reset fresh launch argv, and scoped shutdown/cleanup. Other-provider native argv isolation remained BLOCKED and reset fresh-transcript strong proof remained UNKNOWN; these results do not claim all-provider/all-scenario live coverage or full-workspace fmt/clippy PASS.

## 0.5.109

- Observe short-lived tmux command exits with bounded early polling while retaining the 5s timeout, exit codes, and pipe handling.
- Wake model-catalog discovery on reader completion instead of a fixed 10ms tail sleep; retain the 10s timeout, 100ms oversized-output grace, 1MiB limit, and strict parsing.
- Batch native status process snapshots per tmux endpoint using deduplicated PIDs and the same pid/ppid/stat/comm-only query; preserve the human nine-field and JSON projections.

## 0.5.108

- Scoped shutdown allows up to 500ms for tracked root-process liveness to converge before fresh residual verification; persistent live roots remain failures.
- `models` accepts Cursor's trailing selection tip and discovers Grok's native catalog through PATH-first `grok models`, while retaining fail-closed parsing.
- Multi-node `status` human output shares attach templates by tmux socket/session and shows each observed window.pane target; single-node output and full JSON commands remain unchanged.

## 0.5.107

- Use Pi's native session-only MCP registration instead of requiring a named adapter package during executable/model validation.
- Bind the three Team MCP operations to the observed native or public-bridge tool surface, with owned readiness receipts and fail-closed shutdown when tools remain unavailable.
- Keep explicit Pi MCP disable settings respected; native support requires an enabled MCP consumer. Existing public-bridge compatibility is capability-based, not package-name-based.

## 0.5.106

- Preserve the team session when stopping its last worker; scoped shutdown retains generation-bound process ownership.
- Show accepted model/effort settings in public status and keep start/add help aligned with command specs.
- Use logical Return for tmux submission in legacy and extended-key modes, fixing Pi messages stranded in the composer.
- Remove stale collect guidance. Live acceptance covers Pi/Luna configuration updates, real replies, and scoped shutdown; Pi ultra support is not claimed.

## 0.5.65

- **A-37 shape c: inert provider-exit tail.** After the provider exits, the wrapper records the exit marker and replaces itself with an inert `sh` tail that does not read stdin and ignores `INT` and `QUIT`; it no longer falls back to a command-capable login shell.
- **Provider exit-code observation.** The probe side now captures the exit code immediately following the wrapper marker. A missing, truncated, or non-numeric value is reported as `unknown`; this covers only executions that reached that wrapper line.
- **Delivery output schema: `ack_forced_off`.** CLI and MCP delivery output now includes `ack_forced_off`, defaulting to `false` for backward compatibility. This is a command-output schema addition, not an event schema change.
- **Safer test runners.** `tools/test-fast` and `tools/test-real-serial` create a private temporary root per run, export `TEAM_AGENT_TEST_TMP`, and remove only their own root. A path-budget guard measures the resolved root path. The guard constrains the root only: the 40-byte suffix is the longest value observed on 2026-08-11, not a future upper bound.
- **Distinct runner failures.** Test execution failure, cleanup failure after green tests, and runner setup failure now return distinct non-zero codes (`1`, `2`, and `3`); when both testing and cleanup fail, the test-failure code wins and both statuses are printed.
- **DS-01 result-store wake.** `wait --task <id>` can register before a result is stored and be woken when `report_result` commits the result; the result-watcher recipient is persisted through the v4-to-v5 schema migration with existing rows preserved.
- **A-35 claim confirmation.** `claim-leader` now honors the confirmation gate for a live owner: an unconfirmed live owner is refused, while a dead owner remains reclaimable.
- **A-38 fail-closed subprocess paths.** Test helpers verify that the resolved `team-agent` binary is a file before spawning it and emit an actionable error instead of silently proceeding with a missing executable.

## 0.5.64

- **`remove-agent` 保留角色文件：** 不再删除注册路径下的角色 Markdown；只移除运行时、spec、state 与 health 记录，角色文件继续作为用户资产保留。
- **`start-agent` 判活改为按 pane 归属判定：** 仅当 pane 物理存活且归属 intended session:window 时才视为活；foreign pane 不再造成 `Noop` 假成功。
- **transport 查询失败时保守不重建：** `list_targets()` 失败表示证据缺失，不授权 spawn；`stale_reason=pane_dead` 等明确死亡证据仍照常触发重建。

## 0.5.63

- **行为变更：`abnormal_exit` 不再自动重启席位。** worker 非正常退出仍会产生 `worker.abnormal_exit` 检测、结构化事件和 leader 通知；恢复改由手动命令或编排层决策。
- **为什么删除自动恢复：** 一旦节点被判失败并自动重启，系统可能陷入无限重启，节点永远不可达，而 **leader 永远不知道它不可达**。
- **恢复提示（已知缺陷 A-31）：** 先运行 `start-agent`；如果返回 `Noop` 但席位仍未修复，请改用 `restart`，或执行 remove+add 重建。A-31 计划在下一版修复。
- **删除面与保留面：** 8 个文件 `-1359/+150`；删除 recovery 执行器、退避、重置上限及 7 类 recovery/backpressure 事件。保留 `worker.abnormal_exit` 检测与结构化事件，以及手动 `start-agent`、`reset-agent`、`restart` 的全部语义。

## 0.5.62

- **Release integration:** R3-R5 T2 elimination, A-12/A-13, and launcher crash-family hardening across A-18/A-20/A-20b/A-21/A-22/A-22b.
- Test suite: 16 pending-contract/flaky tests marked ignored for release determinism (tracked privately)

## 0.5.61

- **Feature: case-scoped result reads.** `results --case` adds the approved CLI-only case filter with independent team and case predicates; no result schema, MCP, or watcher behavior changes.

- **Fix: deterministic Claude session addressing.** A preallocated session UUID is now used as an address instead of a scan hint, eliminating the unbounded candidate search path while retaining bounded failure behavior.

- **Contract: exact `report_result` presentation schema.** The public MCP schema now pins the `presentation` object and its accepted fields and values so invalid presentation requests fail closed.

- **Release identity:** all package and binary version surfaces are `0.5.61`. The candidate previously reported the same `0.5.60` version as the stable build, which made the tested artifact indistinguishable and contributed to two silent local-install misidentifications.

### Pre-existing defects shipped with this release

- `.team/bugs/BUG-collect-not-emitted-team-state-not-written-20260731.md`: `collect` does not emit `collect.result` or write `team_state.md`, despite the current product copy.
- `.team/bugs/BUG-local-install-does-not-install-local-code-20260731.md`: the local installer can silently install a prebuilt package binary instead of the local source build.
- `.team/bugs/BUG-caseid-writable-when-route-undeclared-20260731.md`: a producer can set `case_id` when `result_route` is undeclared.
- `.team/bugs/BUG-control-plane-approval-not-auto-cleared-20260731.md`: control-plane approval is not automatically cleared; this is tracked as an observation.

### Known residual unknowns

- The `enum` ordering, duplicate-value behavior, and `description` dimension are not locked.
- Claude-side real-subscription E2E was not run for this candidate.
- Isolation gate R5 still has a harness debt that can report 5/6 for multi-seat runs by treating the test binary as the coordinator binary.

## 0.5.60

- **Fix: `fork-agent` now carries a safe, resumable target identity through the full provider lifecycle.** Fork targets receive their own identity at spawn, and their provider backing is materialized offline before launch without touching the active source rollout. Completion projects the persisted finalize audit, preserves source nonce/session bytes, wires the expected pending id, treats an exact miss as empty instead of guessing, and excludes both the source session id and backing path. UUIDv7 freshness comparisons now use millisecond precision and only exact authority can finalize a pending fork.

- **The 0.5.58 fork-session limitation is closed.** Two authorized V6 real-subscription runs completed 6/6: fork targets acquired distinct captured session tuples while remaining live, message-addressable, restartable, and source-safe. Scanner attribution remains fail-closed for foreign or source-masquerading candidates.

### Independent debt

Three follow-ups remain outside this release: converge the three provider implementations on one materialization authority, replace the current `SystemTime` precision representation with an explicit type, and remove the redundant sort helper.

## 0.5.59

- **Fix: honest delivery receipts for agents that never attached.** Durable sends now report `deferred_reason=never_attached` through the accepted, deferred, and terminal receipt states instead of implying pane delivery. The signed E6/E7 contracts were reanchored together so offline mailbox and host-leader registry paths share the same typed truth.

- **Fix: `report_result` accepts executed evidence without accepting unknown shapes.** The result ingress recognizes the canonical executed-test evidence schema used by workers, while malformed or unknown evidence structures still fail closed. Honest reports are no longer rejected merely because they carry execution proof.

- **Feature: equal send addressing for short and fully logical names.** Within a selected team, a short agent id and its fully logical name are both first-class documented selectors and converge on the same persisted send contract.

- **Fix: BrokenPipe no longer masks an already-persisted send.** CLI stdout failure is separated from the durable message fact, so a closed output consumer cannot turn a successfully stored message into an unexplained delivery failure.

### Independent test debt

`perf_tick_red::p7_orphaned_coordinator_self_terminates_after_workspace_delete` remains a pre-existing orphan-event capture race, not a 0.5.59 regression. Same-condition whole-binary sampling produced candidate `F P P P F P F P P P F P P P P` (4/15) and released 0.5.58 `P P P P P P P P F P P P P F P` (2/15), with the identical `coordinator.exit reason=stop` signature in every failure.

## 0.5.58

- **Feature: bounded, state-authoritative provider context forks.** `fork-agent` no longer treats a 10-second backing-observation window as a hard business failure: cold forks return typed `pending_context_fork` while canonical provider backing converges, preserve the source nonce and source session byte-for-byte, exclude source/foreign candidates, and finalize only a verified distinct target tuple. Five bounded real-subscription gate iterations exercised the fork boundary from setup through first-turn delivery, confirming the typed pending path, nonce inheritance, source safety, and fail-closed attribution.

### Known Limitations

**fork-agent session attribution stays pending** — after `team-agent fork-agent SOURCE --as TARGET`, the forked agent starts correctly, consumes messages sent to it, and responds via its own MCP sender. However, the fork target's Codex rollout inherits the source agent's identity in its `developer_instructions` block, so it never publishes a target-specific identity marker in its transcript. The framework's session scanner (fail-closed by design, guarding against source masquerade attribution — see the 2026-07 replay-storm lineage) correctly refuses to attribute these rollouts, and the target agent remains in `capture_state=pending_context_fork` with `session_id=null` and `rollout_path=null`.

**In-session use is unaffected**: forked agents can be sent messages, execute turns, and produce replies for the entire duration of the current session. Only session-resume (restart/reattach) is affected — because the framework never captured a target-specific session tuple, resuming an existing forked agent from persisted state is not supported. A fresh fork or a fresh clone recovers the seat.

**Root cause and next steps**: fix scheduled for the 0.5.59 fork-identity car (inject target-specific identity into fork spawn's developer_instructions, matching the normal spawn path). RED contract already frozen at commit `b874c1c1` SHA256 `6eb0fc0306b57d6de7070d64ab82b1d8a0d4307edfcf3e20b1e8ac667b0cea2c`. Scanner fail-closed logic (`crates/team-agent/src/provider/session/scanner/common.rs:103-108`) is correct and will remain unchanged; the fix is on the spawn-side identity injection.

## 0.5.57

- **Feature: typed message-state recovery with explicit ownership and bounded transitions.** Durable message dispositions now share one typed state vocabulary, and recovery is owned by the matching blocked condition instead of generic status rewriting. Leader and worker recovery paths are attempt- and age-bounded, preserve stable message identity, and fail closed across foreign owner epochs or ineligible prior states.

- **Hardening: inventory-safe recovery and auditable state transitions.** Historical parked, delivered, acknowledged, consumed, and unrelated rows remain immutable during leader claim; only genuinely blocked rows enter recovery. Claim audit events report typed `by_prior_state` counts, including zero-count slots, and the generic message-mark guard is atomic so concurrent terminal or parked transitions cannot be overwritten by a stale read.

## 0.5.56

- **P0 fix: claiming a leader no longer replays historical parked messages.** `submitted_pending_acceptance` rows have already crossed the physical transport boundary and are now claim-immutable: `claim-leader` and `attach-leader` requeue only genuinely blocked `failed/leader_not_attached` or `queued_until_leader_attach` rows. This stops an unbounded historical replay storm while preserving stable message ids and the existing recovery funnel for messages that were never physically submitted.

- **Release advisory: 0.5.55 is deprecated and must not be used.** Users who installed 0.5.55 should downgrade to 0.5.54 or upgrade directly to 0.5.56.

- **Correction to the 0.5.55 changelog:** its statement that rows already submitted without a provider receipt participate in claim-time at-least-once recovery was incorrect. Those parked `submitted_pending_acceptance` rows are claim-immutable; claim-time recovery applies only to genuinely blocked rows that have not crossed the physical submit boundary.

## 0.5.55

- **Fix: successful `claim-leader` convergence flushes stranded leader-mailbox messages.** The `already_bound` branch now routes through the same mailbox requeue and delivery funnel as a newly claimed leader, so N31/N32 result notifications and direct leader messages cannot remain stranded after receiver convergence. Rows already submitted without a provider receipt participate in explicit at-least-once recovery: the stable message id and receipt token are preserved while a same-pane claim may repeat the physical submit to favor eventual delivery.

## 0.5.54

- **Feature: sink-aware customized message transport.** `send` and `report_result` now route presentation by destination sink instead of flattening every delivery through one generic rendering path. The C6 source-aware contract preserves the frozen MUST-8 amendment semantics, keeps physical delivery separate from presentation, and carries `case_id` fail-closed so missing or mismatched evidence cannot be credited to another delivery case.

- **Fix: Codex weak-window session attribution across allocator and scanner layers.** When multiple same-team workers can see the same weak candidate, the allocator defers weak binding rather than letting an earlier parent consume a worker rollout, while embedded identity remains the preferred positive signal. The scanner now inspects identity in a bounded raw prefix even when a long JSONL record crosses the complete-line cap, allowing the intended worker to capture and preserve its exact session without weakening collision or foreign-session guards.

## 0.5.53

- **Feature: verified agent clone/fork lifecycle.** `clone-agent` copies the latest role into a fresh session, while `fork-agent` preserves verified provider context for Codex, Claude, and Copilot. Per-agent spawn boundaries are captured before transport spawn, backing attribution is provider-scoped and convergence-bounded, concurrent forks require unique backing, and failed operations roll back their own panes, state, and generated artifacts.

- **Hardening: launcher failure attribution without broader cleanup authority.** Launcher stderr is captured as a bounded, redacted diagnostic; every destructive tmux call is preceded by a persisted `transport.pre_kill_audit`; and the same-socket canary proves a launcher failure does not kill a pre-existing session. The original external killer has not been identified: these changes add attribution and observability, not a claimed root-cause fix. The prohibition on adding or expanding `kill-server` or cleanup authority remains in force.

- **Fix: `PaneWorkspaceMismatch` compatibility for explicitly claimed cross-workspace leaders.** A leader observed across workspaces can remain reachable only when the live pane identity, binding nonce, and authorized workspace agree. Recycled panes, missing nonces, and foreign workspaces still fail closed; physical channel selection remains separate from claim authority and endpoint convergence.

- **Regression hardening: four release-gate families.** Canonical Codex fixtures now carry the real cwd shape; fixed-time environment seams are isolated per test; shutdown preserves tombstones when a target session is absent; and leader claims separate canonical team scope, observed live authority, convergence probing, and persisted audit evidence.

## 0.5.52

- **Fix: team-key split-brain — one canonical runtime team key across retirement, restart, and per-team state merge (slices 1 / 2a / 2b).**
  - **Retirement tombstone excludes a removed seat from the restart roster (slice 2a/2b).** `remove-agent` writes a retirement tombstone (`agent_lifecycle.<id>.state=retired`) that survives `restart` without `--allow-fresh`: the dynamic-role source no longer resurrects a retired seat, the seat stays absent from state agents / status / `agent_health` / all five spec reference surfaces, and an explicit same-id `add-agent` clears the tombstone to produce exactly one seat. The remove→add transaction is atomic (a failed force recreate rolls back to the original seat with no stray tombstone).
  - **Per-team state merge scopes topology and receiver authority by team key (slice 2b).** The lock-held persist merge gates topology updates and receiver-observation authority per `(team_key, agent_id)` so a stale coordinator save cannot erase a live sibling's retirement, and an equal-epoch receiver refresh from lease authority is preserved against a stale same-epoch tick save (the slice-2b lost-update family). The legacy `current` physical alias resolves to the active team under a single shared `CURRENT_TEAM_ALIAS` constant, governed by a source-guard so the resolver and the merge cannot silently diverge.

- **Fix: leader-inbound delivery false-liveness — a leader mailbox row is revalidated only against a live physical channel, and the named and internal paths share one socket-authority predicate.**
  - **Revalidation requires a live leader channel, not an attached status string.** A `queued_until_leader_attach` leader mailbox row is only accepted when `resolve_live_leader_channel` confirms the recorded absolute socket matches the transport endpoint and the recorded pane is live; a receiver marked `attached` whose pane is dead keeps the row queued instead of mis-delivering. The revalidation reuses the same row in place (one id, one row, one injection — never a replacement row).
  - **Named send and internal delivery share the single `resolve_live_leader_channel` predicate.** A `--to-name <team>/leader` whose recorded pane id is live only as another workspace's worker is refused (typed `PaneWorkspaceMismatch`) instead of injecting into the reused foreign pane; a legacy receiver record without a `status` field stays backward-compatible (still gated on socket / pane / workspace identity). A unique live leader still resolves and accepts normally.

## 0.5.51

- **Refactor/Hardening: state-write authority + module decomposition campaign (car A + smell-34).**
  - **State-write authority converged.** External direct state saves reduced to zero (38 -> 0); all runtime-state writes route through the repository facade with typed reapply scope (`UpdateStateNote` -> team, `AssignTask` -> root). Three governance gates hardened against escape probes: the allowlist ratchet pins the current authority snapshot (deletion-only), the direct-save family cannot be aliased or imported outside the authority, and every source file touching the runtime `state.json` surface is enumerated.
  - **`send` / `status` / `launch` mechanically decomposed.** `cli/send.rs`, `cli/status_port.rs`, and `lifecycle/launch.rs` were split into focused sibling modules (each < 500 lines) with an acyclic dependency graph; `RuntimeSnapshot` is the sole runtime status read-model assembler. Source-guard contracts read the composite file+sibling surface so a split cannot silently break a guard.
  - **Status agent-detail error priority preserved.** `status --agent <unknown>` reports the unknown agent before decoding any inbox row, so a corrupt stored row can never turn a status query into a storage-layer error.

## 0.5.50

- **Feat/Refactor: message-protocol overhaul M0-M3 — one send surface, sealed identity, everything persisted first.**
  - **`send` surface slimmed with sunset notices.** Canonical usage is now one line: `team-agent send TO MESSAGE... [--workspace] [--team] [--json]`. The positional `TO` accepts the full logical grammar: short id (`w1`, scoped by `--team`), qualified `team/agent`, fully-qualified `workspace::team/agent`, leader form `team/leader`, and comma-list fanout `w1,w2`. Legacy flags (`--to-name`, `--targets`, `--pane`, `--task`, `--watch-result`, `--requires-ack`, `--no-ack`, `--no-wait`, `--timeout`, `--confirm-human`, `--message-id`) keep working through a compatibility window but emit a CommandSpec-driven three-part warning (`deprecated; sunset: next compatibility release; action: ...`) on stderr; `--pane` direct injection is refused with guidance (persist a logical TO instead).
  - **Sender identity sealed (spoof-proof).** `--sender` is gone (unknown flags now fail closed with zero side effects); the persisted sender comes from the framework's trusted runtime identity (typed `TrustedSender`, `TEAM_AGENT_ID` positive source), never from a caller-supplied claim. The MCP send schema likewise drops `sender`/`task_id`/`requires_ack`.
  - **Unified addressing lands one message row before any delivery.** Every accepted logical form funnels into the persisted create-message primitive (store-backed `msg_*` correlation id, one row per recipient); the old `named_send_*`/`pane_send_*` direct-inject paths are deleted. A resolvable worker with a missing pane is accepted and the SAME row advances via the standard delivery blocker (`accepted → queued_pane_missing`), replayed by repair — no synthetic refusals, no bypasses.
  - New permanent contracts: `msg_protocol_m1m3_target_contract` (sealed sender / fail-closed flags / persisted funnel / persist-and-return), `msg_protocol_m2c_to_grammar_contract` (full positional TO grammar matrix), revised `naming_addressing_0545_contract` (canonical `name_not_resolvable` reason, qualified positional accepts+persists).

## 0.5.49

- **Fix: quick-start team identity divergence — one addressable team key across every entry point.** Independent-verifier real-machine finding (O-2, third recurrence of the selector-divergence family): `quick-start` without `--team-id` produced two identities — session/spec used the compiled `TEAM.md name:` while the runtime key fell back to the workspace dir basename — and the three addressing entries then disagreed on the same `--team <displayname>` input (`status` accepted, positional `send` refused `target_not_in_team`, qualified `--to-name` refused `name_not_resolvable`). Fix: quick-start computes ONE canonical team key at entry (explicit `--team-id`/`--name` > compiled spec identity > dir basename fallback) and session/state/runtime-spec-path/worker owner scope all consume it; positional `send` unconditionally forwards `selected.team_key` (never the raw selector) into membership/DB scope; the qualified-name resolver canonicalizes the team token through the same selector (exact-key-wins and fail-closed ambiguity preserved). Legacy diverged workspaces are not migrated; their aliases canonicalize consistently across all entries and `owner_team_id` rows only ever carry the canonical key.
- **Fix: external leader binding lost under the unified key (caught by the release gate).** The rs031 socket contract + a 0.5.47-vs-candidate real-machine comparison showed quick-start run from inside a tmux pane no longer bound the caller pane as `leader_receiver` (state reported `leader_receiver_unbound`). Root: the initial runtime state was seeded without the canonical `team_key`, so the initial owner/receiver binding and the scoped save keyed differently and the binding was dropped. Fix: seed the canonical `team_key` into the initial state before owner binding. Verified: rs031 8/0/1 green, real-machine caller-pane probe binds receiver/owner to the caller pane under the canonical key.
- New permanent contract: `quickstart_team_key_consistency_contract` (canonical-only per constitution review: fresh quick-start single-identity assertion + dual-selector × three-entry consistency matrix + DB owner-scope negative check; legacy diverged coverage carried by lib unit regressions + archived real-machine evidence, honestly deferred per MUST-15).

## 0.5.48

- **Fix: `start-agent --force` duplicate same-role windows + failure-path topology mutation.** User-reported online regression (same agent opened twice: same-name double window/double pane, command still `ok:true`). Root: the Rust cutover dropped Python 0.2.11's force→kill-window→spawn semantics, and the 0.5.46 pre-spawn cohort guard explicitly exempted the fake provider. Fix: the guard is now provider-neutral (provider only decides the command plan, never physical pane uniqueness); same-role cohort observation is fail-closed (`list_targets` errors and Unknown liveness refuse instead of silently passing); spawn identity verification polls bounded (500ms/25ms) for the atomically-returned pane id and precisely `kill-pane`s the just-created pane on any verification/startup failure — a refused start leaves the physical topology byte-identical. `--force` on a live same-role pane is now a zero-mutation refusal; force after the pane died repairs to exactly one pane. Also: `list-panes -F` separator switched to a printable `__TA_FIELD__` sentinel (parser retains tab compatibility). New contracts: `startagent_dup_window_verifier_contract` (real CLI + real tmux, canonical commands), hardened `host_cotenant_death_p0_contract` rollback/observation lanes, spawn retry/rollback unit locks.
- **Fix: `fork-agent` clone unreachable in team scope (false success).** Real-machine first use: `fork-agent --team T` returned `ok:true` with a live pane, but short-name send refused `target_not_in_team`, qualified `--to-name` refused `name_not_resolvable`, and `status --team T` hid the clone — fork registered the clone only in the root projection, never in canonical `teams.<T>.agents`. Fix: fork persists through `StateRepository::save(ForkAgent{team_key,agent_id})` routed to the scoped lifecycle-topology-authority writer (same mechanism as add-agent); team identity is taken once from `SelectedTeam.team_key` (also fixes `TEAM_AGENT_OWNER_TEAM_ID` mis-stamping when forking into a non-active team); a post-save readback gate re-selects the team and verifies the canonical row + pane tuple before returning ok (spawned ≠ registered, fail-closed with full rollback); rollback routes `AgentRollback{Some(team)}` to the scoped deleted-agents writer, preserving sibling teams byte-for-byte. Governance: the two fork direct-save allowlist rows are deleted (BASELINE 70→68). New contracts: `fork_team_scope_verifier_contract` (fork → short send → qualified name → status → retire, claude PATH shim, zero tokens), hardened `med_a7` scoped assertions (root fallback removed), sibling-preservation rollback lane, s1a scoped dispatch expectations.

## 0.5.47

- **Fix: credential redaction at external boundaries — status/MCP/CLI/events/physical logs five outlets.** Introduces a single-entry `redaction.rs` scrubber module (`redact_value`/`redact_str` as the only `pub(crate)` entry points) that recursively traverses `serde_json::Value` (Object/Array/String) to mask sensitive keys (tokens, passwords, secrets, API keys) and URL userinfo (`user:pass@host` → `***:***@host`), preserving key names and URL structure. Applied at all five external boundaries: (1) `status` port JSON output; (2) MCP wire responses; (3) CLI `emit.rs` error output; (4) `event_log.rs` persisted events; (5) `profile_smoke.rs` physical CLI-error log (`safe_error` computed before `fs::write` — zero raw bytes on disk). Idempotent: double-redaction is a no-op. False-positive protection: structural fields (agent IDs, session names, workspace paths) are never masked. New contract: `status_credential_redaction_contract` (RED1 single-entry gate + RED2 structural-field preservation). Reported by remote-control fleet (direct escalation). Note (D-o): ExitCode for unknown subcommand remains Error (1) as of 0.5.45 — see 0.5.45 entry.

## 0.5.46

- **Fix: P0 worker cohort R1 — caller-env teardown isolation + restart/start-agent force-cohort dual-live + codex capture weak attribution + reset without proof + abnormal misclassification + atomic tmux spawn identity.** Five-chain P0 fix cohort plus R1 readiness fix: (1) Caller-env teardown isolation: e2e framework strips `TMUX`/`TEAM_AGENT_*` env vars before test workers, preventing teardown from killing the real team-agent session. (2) Restart/start-agent force-cohort: both paths validate cohort consistency before proceeding, preventing dual-live worker collisions. (3) Codex capture weak attribution: capture path gains positive-evidence attribution guards for codex session matching. (4) Reset without proof: `reset-agent` requires an observable evidence signal before writing reset intent. (5) Abnormal misclassification: abnormal exit classifier gains provider/model context from captured worker record. (R1) Atomic tmux spawn identity: restart now binds state to an atomic tmux spawn identity, preventing readiness_timeout when the tmux pane output identity drifts between spawn and writeback. New contracts: `host_cotenant_death_p0_contract` + R1 spawn identity contracts. Note (D-q): 147 source files exceed the 500-line soft guideline — existing debt, no new violations in this PR.

## 0.5.45

- **Feat: named addressing — bare `--to-name` consumes `--team` + scope-safe suggestions + human N38 保真.** `send --to-name NAME` now resolves names without requiring `--team` when the name uniquely identifies a target across all known teams; ambiguous names produce ranked scope-safe suggestions (levenshtein-based, pure-function `name_similarity.rs`). Human N38 message fidelity preserved end-to-end. **Breaking (D-o): ExitCode for unknown subcommand changed from Usage (2) to Error (1).** Scripts that test `$? -eq 2` for unrecognized commands must be updated to check `$? -eq 1`. This aligns exit semantics with the documented error/usage distinction.

## 0.5.44

- **Fix: debt sweep B — B1 canonical target resolution + B2 wrapper subtree provider evidence + B3 cross-provider env isolation + B4 bang gate harness.** B1: canonical target resolution now correctly resolves checked_paths entries against the current workspace rather than drifting to prior values during takeover scenarios. B2: wrapper subtree provider detection gains positive-evidence signals for node/bash-wrapped codex processes, preventing provider_not_foreground false negatives. B3: team-agent coordinator now strips inherited CLAUDE_CODE_SESSION_ID and related CLAUDE_CODE_* env vars when spawning workers, preventing cross-provider session identity leakage confirmed via ps eww on the remote-control fleet. B4: bang gate harness executes real private-socket tmux + real add-agent with success/failure dual-outcome assertions (add_agent.rollback event, old session survives, mcp.server_exit absent); --contract-check retained as lightweight self-check. Governance: StateWriteIntent::LeaderBindingRestoreNonTargetTeams typed route for scoped-claim saves; s1a 5/5 green, BASELINE 70 unchanged.

## 0.5.43

- **Chore: debt sweep A — short socket path + exact teardown + D-j mutation-in-place + fmt + CI fixes.** S1: tmux socket paths now use a deterministic short path (<100 chars, fail-closed) preventing "File name too long" errors on macOS sandboxed temp dirs. S2: teardown contract covers exact-owned and foreign-session scenarios with explicit Drop ordering and loud escape paths; blanket kill is prohibited. S4: eprintln cleanup (remove 3), packaging serialization anchored via env vars ×4, line-count gate made self-contained. S5 (D-j): clear_stale helper is pure mutation (zero I/O); attempt_due_recoveries uses exactly one load with sequence load→mutate→save→collect on the same Value; allowlist row migrated to containing function. S6: cargo fmt --all (253 files, no logic change). Backlog observations D-j/D-k/D-l/D-m all consumed — backlog reaches zero for the first time.

## 0.5.42

- **Chore: S1b writer cluster migration — CoordinatorTick + ClaimLeader → StateRepository (governance phase 5).** Migrates the CoordinatorTick and ClaimLeader write paths to route through StateRepository, reducing external direct-write points from 44 to 41 (BASELINE 73→70). All three migration points are byte-identical to prior direct calls; no helper, save_hook, or load/retry/cache semantics changed. Completes the five-phase governance arc (G0→S1a→C1→C2→S1b). Ledger contract: governance_writer_cluster_count=70 (5/5 cases).

## 0.5.41

- **Fix: fault invisibility — RuntimeFreshness + worker wrapper detection + host_boot heartbeat + stale diagnose (S1-S5).** Adds a RuntimeFreshness signal derived from host boot time (linux /proc/uptime, macOS sysctl kern.boottime) emitted in every heartbeat payload. The status renderer gains a stale-issue diagnose path triggered by three independent conditions: host_boot_mismatch (coordinator from prior boot), worker_provider_exited (wrapper exit detected), and coordinator_unavailable (no positive evidence, not already UNKNOWN). Worker liveness now uses an eight-level positive-evidence sequence with marker-based detection preceding legacy pane_pid checks; marker absence → Unverifiable rather than alive. Canonical UNKNOWN takes precedence over coordinator_unavailable to avoid double-stacking with the 0.5.35 R4 guard. Consumes D-m backlog item (0.5.39). New contract: fault_invisibility_0541_contract.

## 0.5.40

- **Fix: build-before-destroy Slice3 — deferred teardown + snapshot rollback (P0 Slice3).** When a restart is requested while an existing team is live, the coordinator now builds the new session first (deferred mode) before tearing down the old one. A dirty-topology gate refuses the build if the old session is in an ambiguous state. On failure mid-build, the coordinator rolls back from a pre-build snapshot (double-write to state.agents + teams.<key>.agents using canonical team_key). If the new tmux server crashes mid-flight (session_disappeared), the coordinator stops rather than cascading a pop. The old teardown path (session_disappeared_after_spawn) is preserved byte-identical for non-deferred restarts. New contract: restart_build_before_destroy_0540_contract.

## 0.5.39

- **Fix: tmux blast-radius containment — private socket + wrapper lifecycle (P0 Slice1+Slice2+§11.1B).** Workers now spawn inside a private tmux socket (`tmux -L ta-<epoch>`) so that `kill-server` affects only the team-agent session tree, not the user's ambient tmux server. Added a wrapper lifecycle layer (Slice2) covering all daemon worker spawn sites (first/into/adaptive), ensuring pane death is detected when the wrapper exits. Thin Slice1 removes the legacy `kill-session` shape-fallback. B-classifier upgraded to pure-observation: `classify_tmux_server_error` emits diagnosis only, no recovery actions. D-k/D-l backlog items consumed (stagger reverse-guard contract + stale comment). New contracts: tmux_server_death_0539_contract + parallel_spawn_stagger_reverse_guard.

## 0.5.38

- **Feature: startup latency instrumentation + bounded parallel worker spawn (Step 1+2).** Added per-worker spawn timing telemetry emitted to events.jsonl (worker.spawn_timing with queued_at, spawn_start_at, spawn_end_at, elapsed_ms). Fresh/FreshAfterMissingRollout restarts now spawn workers concurrently via a bounded Condvar submission gate (max 4 in-flight), reducing wall-clock startup time from O(N) serial to O(⌈N/4⌉) parallel. Resumed restarts remain serial (session_disappeared semantic requires deterministic ordering). New contract: startup_latency_contract (856 lines, golden fixture regen for 5 existing fixtures).

## 0.5.37

- **Fix: recovery terminal idempotency — skip dispatch and clear stale due-time (R5 restart storm).** Terminal recovery intents (succeeded/blocked/exhausted) were re-dispatching on every tick because the due-time filter did not exclude them and the dispatch path did not clear next_retry_at. Fixed by: (1) clearing stale terminal next_retry_at at the top of attempt_due_recoveries before collecting; (2) restricting collect_due_recovery_agents to scheduled/running status only; (3) removing next_retry_at on write_recovery_intent_result for terminal transitions. New contract cases: r8 terminal idempotency (positive) + r8 non-terminal still dispatches (negative guard).

## 0.5.36

- **Fix: API error recovery — bounded retry, backpressure, copyable state (supermarket P2).** The coordinator now detects repeated API errors (429/5xx) via the abnormal exit watcher and enters a bounded retry/backpressure mode: exponential back-off with a configurable retry budget, a canary-first strategy for 429s, and explicit noop paths when recovery is not applicable. Recovery intent is persisted atomically post-save (outside the pre-save window) and never synthesizes hidden provider turns or SDK calls.
- New contract: api_error_recovery (8 cases covering R4 backpressure, R5 budget exhaustion, R6 pre-save isolation, R7 no-SDK invariant).

## 0.5.35

- **Fix: managed-leader Ctrl+C reentry (user-reported).** When a managed leader pane received Ctrl+C and restarted, the coordinator would not recognize it as the same logical leader, causing a new unmanaged binding and orphaning the prior team session. Added a thin detection gate (different_pane check + LEADER_SESSION_PREFIX + socket match) that routes matching restarts through ManagedReentry instead of fresh binding.
- **Fix: status renderer UNKNOWN canonical precedence (R1 renderer layer).** The HTML/summary renderer used legacy worker_state as the primary signal for UNKNOWN, occasionally overriding the canonical classification. Canonical unknown (worker_state==UNKNOWN || activity.status==Uncertain) now takes early-return precedence over legacy health fallback.
- New contract: managed_leader_provider_reentry_contract (4 cases).

## 0.5.34

- **Fix: fake READY is structural-non-busy, not idle (0534).** The fake READY marker used by fake_worker.rs was being classified as an idle prompt (has_idle_prompt=true), causing worker_state=PROBABLY_IDLE and agent_health=IDLE post-restart. This violated the unknown-never-idle discipline: READY is the fake worker's boot heartbeat, not proof of an idle shell. Fixed by introducing a distinct has_fake_ready_structural flag that returns Uncertain (not Idle), preserving latest_pane_signal_is_structural=Some(_) so the 0532b freshness gate still suppresses false-busy last_output_at. New contract cases: R1 READY-not-idle assertion + fake WORKING still BUSY guard + real idle prompt still IDLE guard.

## 0.5.33

- **Fix: tighten jsonl freshness boundary + fix fixture mtime (0532b).** The freshness classifier used a non-strict less-than-or-equal boundary when comparing transcript mtime against spawned_at, causing a transcript written at exactly spawned_at to be classified as "working" instead of "uncertain". Changed to strict less-than so only transcripts written strictly before spawn are treated as stale. Also corrected the contract fixture to set mtime to spawned_at+1s (strict post-spawn) to match the intended semantic.

## 0.5.32

- **Fix: restart recovery precision — clear per-agent activity on new cohort (0532).** When a restart creates a new cohort, per-agent activity records from the previous cohort were not cleared, causing the coordinator's tick loop to misattribute stale activity to the new agent. This produced false-positive "agent is healthy" readings immediately after restart (the new agent had not yet sent any activity), masking delayed-start failures and preventing the recovery watchdog from triggering. Per-agent activity is now explicitly zeroed at cohort promotion.
- **Chore: C2 command deletion — internalized repair surfaces removed (net -1117 lines).** The `repair-state`, `doctor --repair`, and related diagnostic-repair command surfaces have been deleted from the CLI. Their functionality is now internalized: the coordinator self-heals on startup and the `alive` predicate prevents unsafe saves. Externally-triggered repair is no longer needed. New contract: `c2_command_internalization_deletion_contract` (8 cases).

## 0.5.31

- **Fix: reboot recovery follow-up — complete topology rebuild and lease handoff (0531).** Completes the reboot recovery path introduced in 0.5.29: the adapter layer now surfaces the rebuilt topology to the lease subsystem, ensuring the leader lease is re-acquired against the new pane IDs after recovery. Previously, recovery rebuilt the internal topology but did not propagate it to the adapter, leaving the lease pointing at stale pane handles and causing `send` and `restart` to fail after the first successful `status`. Also fixes `rebuild.rs` to handle the case where the restart target's pane has been reassigned in the new tmux session. New contract: `reboot_recovery_followup_0531_contract` (4 cases).

## 0.5.29

- **Fix: P1 — recover from stale tmux topology after reboot (0529).** When the system reboots while a team is active, the tmux topology (pane IDs, session names) becomes stale. The recovery path now detects this condition and rebuilds the topology from the coordinator's persisted state, unblocking `status`, `send`, and `restart` commands that previously deadlocked waiting for pane acknowledgment from a dead tmux session. New contract: `reboot_tmux_recovery_deadlock_contract` (8 cases).
- **Fix: P2 — restart merges add-agent dynamic role source, prevents SaveConflict (0530).** When `restart` revives a worker that was originally started with `add-agent`, it now merges the dynamic role source (role file path / inline role) from the original add-agent invocation. Previously, restart reconstructed the worker spec from static team spec only, omitting the dynamic role, which caused a SaveConflict when the restarted worker's spec diverged from the persisted team state. New contract: `add_agent_restart_saveconflict_contract` (4 cases).

## 0.5.28

- **Fix: restart now gates on projection alias identity (supermarket case layer-2 root fix).** When `restart` resolves the target agent, it now validates that the projected alias resolves to the same canonical identity as the currently-registered entry, preventing a stale alias from silently routing a restart to the wrong agent. Previously, a projection alias that had drifted from the canonical agent identity could cause restart to revive a different (sibling or predecessor) agent without surfacing an error, leaving the team in an inconsistent state.
- **New: `stale_team_projection_alias_contract` (3/3).** Contracts cover: stale projection alias does not route restart to wrong agent, alias identity gate rejects mismatched projection, canonical-alias round-trip is stable after coordinator restart.

## 0.5.27

- **Fix: shutdown now stamps projected top-level team as terminated (supermarket case root-cause).** When `shutdown` kills a session, it now stamps the projected top-level team (the team whose coordinator owns the session) as non-alive in state, preventing stale topology conflicts on the next `add-agent` or `start`. Previously the team entry remained alive after the coordinator process was killed, causing save conflicts when sibling workers' stale state files referenced the now-dead socket. The stamp is written before the kill signal is sent, ensuring consistency even if the coordinator does not exit cleanly.
- **Fix: `lsof --cwd` timeout in shutdown is diagnostic-only, not a partial-shutdown signal.** If the `lsof` invocation used to enumerate cwd-holding processes times out, shutdown now records a diagnostic event and continues rather than treating the timeout as evidence of a partial shutdown. Previously a slow `lsof` could abort the shutdown sequence prematurely.
- **New: `shutdown_kill_plan` contract (guard + RED tier).** Contracts cover: shutdown stamps projected top-level team non-alive before kill, lsof-cwd timeout is diagnostic not a shutdown partial, shutdown kill plan records the projected team key, guard contract rejects shutdown that skips the stamp step.

## 0.5.26

- **Fix: `alive` predicate narrowed to exclude stale topology conflicts (supermarket case).** The `alive` check previously returned `true` for teams with a stopped coordinator but a running sibling worker whose state file still referenced the old coordinator socket. This caused save conflicts when `add-agent` or `shutdown` tried to write team state while a dead sibling's stale topology was still considered live. The predicate now requires both the coordinator and all referenced workers to be running under a consistent topology. A stopped coordinator stamps the team as non-alive regardless of sibling worker state.
- **Fix: explicit-team fallback for `purge-agent` and `add-agent` downstream failures.** When `add-agent` fails downstream (e.g., worker spawn error), the spec and state rollback now uses the explicit team key from the request rather than re-deriving it from the potentially-partially-written state, ensuring retry is clean. `purge-agent` help and dispatch are now consistent in how they handle the explicit-team argument.
- **New: `stale_team_saveconflict_contract` (6/6).** Contracts cover: dead sibling stale topology does not block live team save but running sibling still conflicts, shutdown session killed stamps team non-alive, legacy all-stopped team is not alive but empty bootstrap remains alive, repair-state does not treat stopped current as alive ambiguity, add-agent downstream failure rolls back spec and state cleanly, purge-agent help and dispatch are consistent.

## 0.5.25

- **Fix: team runtime state path now uses B3 team-key layout, not legacy runtime-root layout (Foundation-0 F0-3).** The path preview surfaced in `status`, `diagnose`, and MCP tool responses previously showed the old per-session snapshot root. The path is now computed from the canonical B3 team-key layout (`~/.team-agent/teams/<team-key>/`) so callers see the correct authority path without reading legacy locations. New contract: `b0_reader_hideone_audit_contract` (5/5), covering that product readers never consume a legacy snapshot without a diagnostic marker, and that stale snapshots cannot influence delivery target resolution, restart preflight, or readiness diagnosis.
- **Fix: alpha migration gate — Foundation-0 observability surface (Foundation-0 F0-4).** The alpha migration gate now surfaces structured observability: `a0_transition_response_names_message_identity_distinctly_from_task_identity` ensures the response fields that name a message and name a task remain distinct, preventing attribution collapse during the Foundation-0 migration window. Legacy 0.5.x workspaces load without destructive B1 conversion. Stale legacy snapshots are marked or reported and never consumed by product readers. New contract: `f0_alpha_migration_gate_contract` (4/4).

## 0.5.24

- **Fix: `report_result` attribution fallback is now bounded (Foundation-0 F0-1).** A newer, non-reportable direct-message turn blocks the old-task fallback path. Previously, if a newer turn arrived between task delivery and `report_result`, the attribution could fall back to an older task even though the newer turn had no reportable task. The fallback now stops at the newest non-reportable direct turn and emits a structured `attribution_bounded_warning` so operators can observe when bounding occurs. New contract: `a0_current_turn_attribution_contract` (5/5).
- **Fix: legacy per-session snapshot retired as an authority source (Foundation-0 F0-2).** The authority save path no longer writes to the legacy per-session snapshot location. Any legacy snapshot that still exists on disk is preserved but tagged with `_not_authoritative` metadata, and all read paths that previously used it as an authority source now treat it as diagnostic-only. This eliminates the class of stale-route bugs where an old snapshot overrode a live authority state. New contract: `b0_legacy_snapshot_nonauthority_contract` (3/3).
- **Doc: coordinator health conditional fields default to healthy when absent (0.5.23 wire doc debt).** The coordinator health wire format documents that fields introduced in 0.5.23 (`service_available`, `newer_daemon_preserved`) are absent when the corresponding condition is not triggered — callers must treat absence as the healthy/default state, not as an error.

## 0.5.23

- **Fix: coordinator health now uses two independent predicates: `service_available` and binary identity.** `service_available` checks that the coordinator process is alive, the wire protocol version is compatible, and the schema version is compatible — these are the conditions required to serve an MCP client. Binary identity (binary path + `PKG_VERSION`) is checked separately and governs rotation. A compatible newer coordinator daemon that passes `service_available` is now allowed to stay live and serve older-version MCP clients, fixing the worker→worker cross-version delivery rejection that occurred when a newer coordinator was incorrectly rotated out by an older caller.
- **Fix: `start_coordinator` direction guard — only same-version or newer callers may rotate the coordinator; older callers preserve a compatible newer daemon.** When `start_coordinator` is called by a caller whose binary version is older than the running coordinator, it writes a `newer_daemon_preserved` diagnostic event and returns without downgrading the coordinator. This eliminates the version ping-pong risk where alternating old and new callers could repeatedly rotate the coordinator.
- **Fix: binary drift at enqueue time writes a diagnostic event.** When a message is enqueued against a coordinator with a binary identity mismatch, a structured diagnostic event is recorded, giving operators visibility into drift without requiring a manual `diagnose` run.
- **Binary protocol and schema incompatibility remain hard fail-closed.** Only binary drift is relaxed to allow compatible service; wire protocol mismatches and schema version mismatches still fail immediately without delivery.
- **New: `coordinator_service_compat_contract` (5/5).** Contracts cover: newer daemon is service-compatible for same-protocol MCP send, older caller does not downgrade a newer daemon, newer caller still rotates an older daemon, MCP lifecycle reset cannot rotate a newer daemon down, protocol mismatch fails closed without side effects.
- **Updated: `loud_ensure_contract` (6/6).** New contract: old caller must not rotate a newer compatible coordinator (guard).

## 0.5.22

- **Fix: coordinator-dependent mutating commands now loudly ensure a live coordinator (`loud ensure`).** When `send` encounters a coordinator in `Missing` or `Stale` state (binary identity mismatch), it automatically spawns or rotates the coordinator before delivering the message. The response and lifecycle events declare the action loudly: `coordinator_auto_restarted` flag, previous coordinator state, new coordinator identity, and a `coordinator.ensure_restarted` event are all emitted so operators can audit the transition. If the coordinator cannot be brought up, the command remains fail-closed — no silent delivery against a dead coordinator.
- **Read-only commands are unchanged:** commands that do not mutate team state continue to report a dead coordinator without spawning, preserving the existing behavior.
- **Dirty topology and other guards remain higher priority than `loud ensure`:** the ensure path is bypassed when the topology guard would refuse the operation, so safety rails are not weakened.
- **Upgrade experience improvement:** after a CLI upgrade, users no longer need to manually run `team-agent restart` to rotate the coordinator to the new binary. The first mutating command (e.g. `send`) automatically ensures the coordinator is on the current binary.
- **New: `loud_ensure_contract` (5/5).** Contracts cover: mutating send ensures missing coordinator, mutating send rotates stale coordinator, read-only commands report dead coordinator without spawning, loud ensure does not bypass dirty topology refusal, explicit restart semantics remain unchanged.

## 0.5.21

> **Note:** 0.5.20 contains a coordinator shutdown timeout defect (daemon sleep not interrupted on SIGTERM). Users on 0.5.20 are advised to upgrade directly to 0.5.21.

- **Fix: coordinator shutdown no longer times out waiting for the daemon sleep to expire.** The coordinator daemon loop previously slept in a single uninterruptible sleep call, causing `shutdown` to block for up to the full tick interval (default 30 s) before the coordinator acknowledged the stop signal. The daemon sleep is now split into ≤100 ms slices, each checking the shutdown flag, so the coordinator responds to SIGTERM within one slice. The `coordinator.exit` event continues to record `reason=signal` for audit, unchanged.

*(Includes all fixes from 0.5.20: coordinator heartbeat sidecar, `doctor --gate orphans` workspace scoping.)*

## 0.5.20

- **Fix: coordinator tick now emits a persistent heartbeat sidecar (`coordinator_tick.json`).** Each tick writes an extended identity snapshot — `pid`, `boot_id`, binary path, `phase`, and tick start/end timestamps — to a sidecar file beside the coordinator socket. On exit, the coordinator appends a `coordinator.exit` event carrying `reason` (`startup_error` / `panic` / `signal` / `stop`). For SIGKILL-class deaths (where the exit handler cannot run), the heartbeat window boundaries are used to bound the estimated time of death, enabling post-mortem forensics on silent coordinator exits (the external-project silent-death incident that drove this change).
- **Fix: `doctor --gate orphans` now defaults to the current workspace scope.** The orphan scan previously identified any `team-agent` coordinator process as a potential orphan regardless of which workspace it belonged to. Coordinators belonging to other projects are now placed in an `ignored_foreign` list and excluded from gate evaluation and kill candidates — only coordinators whose workspace path matches the current workspace are assessed. This eliminates the `dirty_003` class of false-positive orphan flags where a live coordinator from an unrelated project (e.g., `future_auto`) was incorrectly gated.
- **New: `coordinator_lifecycle_forensics_contract` (5/5) and `doctor_orphans_scope_contract` (4/4).** Two new contract suites cover: heartbeat sidecar written on every tick, exit event appended on clean stop, SIGKILL death bounded by heartbeat window, and orphan scan correctly scopes to current workspace and places foreign coordinators in `ignored_foreign`.

## 0.5.19

- **Fix: `diagnose` now surfaces coordinator health as first-class issues.** Three new issue IDs are emitted when the coordinator is in a degraded state: `coordinator_unavailable` (process dead or socket unreachable), `coordinator_stale_identity` (binary path or version does not match current executable — same source of truth as the rotation check), and `coordinator_schema_incompatible` (message-store schema version mismatch). Each issue carries a `repair` suggestion (`restart` or `repair-state`) so operators can act without reading source code. This closes the "diagnose green but send broken" blind spot confirmed by an external-project incident where `diagnose` reported no issues while `send` was failing due to a stale coordinator identity.
- **Fix: `restart` compatibility flag now has semantic documentation.** The `--compat` / `bool` flag on `restart` previously had no description in `--help` or internal docs. The flag meaning (allow restart across coordinator schema versions without rotation guard) is now documented in both the CLI help text and the structured output.

## 0.5.18

- **Fix: coordinator version-aware rotation.** Coordinator metadata now embeds binary identity (`current_exe` path + `PKG_VERSION` as canonical truth). On startup, if the running coordinator's identity does not match the current binary or the metadata is absent (legacy), `rotation_required` is set, the stale process tree is stopped, and the current binary is spawned in its place. Same-version coordinators that are healthy are treated as idempotent — no rotation occurs.
- **Fix: `shutdown` now uses three-branch stop strategy.** Three shutdown paths are distinguished: bare coordinator (no workers), scoped-last-live (coordinator is the last live process in the team scope), and scoped-live-sibling (coordinator with surviving sibling workers). Each path carries a `coordinator_stop_reason` field for audit and diagnostics.
- **Fix: `restart`, `status`, and `collect` now return a structured coordinator object.** The coordinator section of these command outputs now includes `status`, `pid`, binary identity fields, and `rotation_reason`, giving operators full visibility into coordinator lifecycle state without inspecting raw process tables.
- **Fix: `phase_golden` normalizer now correctly token-substitutes debug build binary paths under custom `CARGO_TARGET_DIR`.** The golden normalizer's bin-path token substitution previously missed paths under non-default `CARGO_TARGET_DIR` layouts. The `<TEAM_AGENT_BIN>` token now matches the actual debug binary path in all CARGO_TARGET_DIR configurations, eliminating the environment-specific phase B–F flake. (Second-effect evidence: `--lib` 1573/0 zero-exemption on this machine after 0.5.18 lands.)
- **New: `coordinator_version_rotation_contract` (6/6).** Contracts covering: rotation triggered on binary mismatch, legacy coordinator without metadata triggers rotation, same-version healthy coordinator is idempotent, rotation stops old process tree before spawning new, post-rotation coordinator carries current identity, `coordinator_stop_reason` field is present in shutdown output.

## 0.5.17

- **Fix: test isolation — `HermeticTestEnv` enforces four isolation planes (HOME / registry / socket / env).** A new `HermeticTestEnv` helper in `tests/support/hermetic.rs` provides a per-test isolated HOME directory, a private leader-registry database, an independent socket path, and a clean `TEAM_AGENT_*` environment block. A compile-time static guard prevents tests that call the real registry or real HOME from compiling without opt-in annotation, making side-effect leakage a build error rather than a flaky failure.
- **Fix: `phase_golden` sequential-order pollution eliminated in matching environments.** With `HermeticTestEnv`, the phase B–F golden fixtures no longer share state with the host's active coordinator or with each other. In environments where all four isolation planes are satisfied, both `--lib` and `--tests` gates now pass with zero exemptions. (Note: environments with a custom `CARGO_TARGET_DIR` path not yet covered by the golden normalizer's bin-path token may still see B–F red — tracked as follow-up H5.)
- **Fix: `restart` auto-attach now registers as the fifth restart-source entry (`source=restart-auto-attach`).** The auto-attach path after `restart` was not emitting a registry entry, causing `team-agent status` to show a gap in the attach-source timeline. The entry is recorded as best-effort (failure does not abort restart) and carries `tmux_endpoint_source` for audit.
- **Fix: real HOME registry no longer polluted by test fixtures.** Tests that previously called `register_leader` or `claim_endpoint` against the real `~/.team-agent/registry.db` now operate against the hermetic fixture database, eliminating the class of failures where a test fixture collided with a live host session (e.g., `team-video-workflow` socket conflict).
- **New: `test_isolation_escape_contract` (6/6).** Six contracts verify: HOME isolation, registry isolation, socket isolation, env isolation, no cross-test state leakage, and static guard prevents unannotated real-registry calls.

## 0.5.16

- **Fix: `report_result` attribution now uses physical submit boundary (0.5.14/0.5.15 frozen bug — attribution race).** `current_turn` was armed at coordinator start, causing any `report_result` injected before the worker's physical submit window to steal attribution from an unrelated task. A `SubmitObserver` now arms `current_turn` only after a successful tmux Enter injection and before the validation poll, ensuring attribution is live only inside the true physical submit window. Fallback priority is: explicit `task_id` → current-turn (armed) → last-delivered → task-row lookup.
- **Fix: `target_resolved` no longer acts as an attribution source.** The `message_is_reportable` predicate previously included `target_resolved` messages, allowing resolution events to steal task attribution. `target_resolved` is now filtered out by `latest_reportable_message_from_db` which requires an independent predicate excluding this event type.
- **Fix: endpoint convergence is now persisted before the converged response is returned (0.5.14/0.5.15 frozen bug — persistence race).** `persist::preserve_latest_endpoint_convergence_fields` uses an epoch-aware monotonic guard (`owner_epoch` CAS) to prevent a stale coordinator `save` from rolling back a freshly written convergence marker. `lease::verify_persisted_topology_convergence` performs a read-back verification on both the state file and the in-memory view before returning `converged`, ensuring the caller never receives a false-converged signal.
- **New: `endpoint_convergence_persistence_contract` (3/3).** Contracts covering: convergence is persisted before response, stale coordinator save cannot roll back convergence, restart refused-dirty-topology does not boot coordinator.
- **New: `result_attribution_race_contract` (2/2).** Contracts covering: physical submit window `report_result` without `task_id` belongs to the direct message, `target_resolved` without physical submit does not steal a no-task report.

## 0.5.15

- **Fix: `restart` now uses the converged endpoint for both spawn and attach commands (0.5.14 frozen bug).** After a successful `claim-leader` or `takeover` that triggered endpoint convergence, `restart` still opened workers on the old socket because spawn and attach commands were rendered from three independent state reads. A single `ResolvedRestartContext` (field: `selected`, `transport`, `tmux_endpoint_source`) is now resolved once at restart entry and threaded through the entire path, eliminating the stale-socket false-green loop.
- **Fix: attach commands are now rendered from the same transport as spawn.** `tmux_backend::attach_command_for_transport_session` and `attach_command_for_runtime_state_session_or_workspace` are new helpers that derive the attach socket directly from the restart transport, ensuring spawn and attach always target the same tmux server.
- **New: `spawn_argv` lifecycle event includes `tmux_endpoint` and `tmux_endpoint_source` metadata.** The `spawn_agent_window` event now carries the socket path and its provenance (`"transport"`, `"state"`, or `"workspace"`) so operators and tests can audit which endpoint a worker was spawned on.
- **Fix: `phase_golden` normalizer now token-substitutes endpoint paths by value shape.** The `value_looks_like_endpoint_path` predicate identifies socket paths by their structure (prefix + hex segment) rather than by field name, so any new endpoint-carrying field in golden fixtures is automatically normalized to `<SOCKET>` without requiring golden updates.
- **New: `claim_endpoint_convergence_contract` RED A–D (8/8).** Four additional restart-context tests cover: attach commands use the converged endpoint, spawn records the converged endpoint in metadata, transport and attach share the same state-selected endpoint, and legacy per-team snapshot endpoints are ignored by restart.
- **New: `lifecycle_transport_resolver_batch1` guard (4/4).** Structural guard confirming `rebuild.rs` migrated out of the raw-call allowlist and the three single-source resolver symbols are present.

## 0.5.14

- **Fix: claim/takeover success path now converges the tmux endpoint when the old leader server is dead.** When `claim-leader --confirm` or `takeover --confirm` succeeds, the topology layer now evaluates an `EndpointConvergenceDecision` and, if the old server is confirmed dead, rebinds the team's canonical socket to the new endpoint before returning. The leader emits a `leader_receiver.tmux_endpoint_converged` lifecycle event to confirm the switch. Previously the old endpoint persisted in stored state, causing every subsequent `restart` to return `refused_dirty_topology` (tmux_endpoint_socket_conflict + leader_receiver_socket_mismatch) indefinitely — a deadlock that required manual intervention.
- **Fix: `refused_dirty_topology` exit eliminated from claim/takeover success path.** The `tmux_endpoint_socket_conflict` and `leader_receiver_socket_mismatch` issue IDs are no longer raised after a successful claim or takeover when the old server is dead; endpoint convergence at bind-time removes the conflict before restart sees it.
- **New: `claim_endpoint_convergence_contract` (4/4).** Four contract tests cover the convergence path: RED1 fixture setup, RED2 convergence decision emitted at claim time, RED3 subsequent restart exits cleanly, RED4 `leader_receiver.tmux_endpoint_converged` event is recorded.
- **Fix: R1 harness bypass in legacy bare-pane claim deadlock contract.** The harness now has a second gate for legacy bare-pane fixtures that lack a convergence spec, preventing the fixture from being skipped silently when the primary spec path is absent.

## 0.5.13

- **Fix: claim/takeover guards now use full 5-tuple matching (E51 — sixth pane-identity case).** The `attach-leader` claim and worker takeover paths previously compared bare `pane_id` strings when deciding whether an existing binding should block promotion. A new `WorkerPaneBindingMatch` classifier now evaluates the full `(endpoint, session, window, pane_id, pane_pid)` tuple: only an exact-match live binding blocks; stale or legacy bare-pane records are classified as `DiagnoseOnly` and do not prevent the claim from succeeding.
- **Fix: stale and legacy bare-pane records are diagnose-only, not blockers.** Bindings recorded before 5-tuple validation was introduced (legacy) and bindings whose tmux pane no longer exists (stale) are surfaced by `diagnose` under the appropriate topology issue IDs but no longer cause `attach-leader` or takeover to return `refused_dirty_topology` indefinitely. This eliminates the deadlock where a stale legacy binding prevented any future leader from attaching.
- **Fix: `refused_dirty_topology` next-actions are now executable.** When a genuine dirty-topology refusal does occur (live split-brain), the returned `next_actions` list contains commands the operator can run immediately to resolve the conflict, rather than advisory prose.

## 0.5.12

- **Fix: stale worker pane now accepted to inbox then replayed after `start-agent` (B-case).** In 0.5.11, a blocked message to a stale worker pane was refused at the send layer — the message was never persisted, so there was nothing to replay when the correct pane re-attached. The send path now accepts the message and writes a `queued_pane_missing` row to the inbox while still refusing physical injection to the stale target. When `start-agent` subsequently refreshes the pane tuple, the same `message_id` is automatically replayed exactly once, completing the pane-identity family's replay-ability guarantee introduced in 0.5.11.

## 0.5.11

- **Fix: pane-identity family root cause — worker delivery, named addressing, and restart now all converge on `(endpoint, session, window, pane_id, pane_pid)` 5-tuple validation.** A bare `pane_id` was previously accepted as a delivery target without cross-checking the enclosing window and tmux socket endpoint, allowing messages to land on reused pane IDs from other sessions or sockets. All three delivery paths now reject a cached binding unless the full 5-tuple matches the live tmux state.
- **Fix: stale pane bindings are now fail-closed.** When the topology check finds that a cached pane is missing or belongs to a different window (`queued_pane_missing` / `stale`), the delivery path refuses rather than falling through to a silent drop. The E6 offline-mailbox path accepts the message to disk so it can be retried when the correct pane re-attaches.
- **Fix: restart refuses dirty topology before kill/spawn.** The restart path now emits a `refused_dirty_topology` lifecycle event and returns an error if the current tmux state conflicts with the stored binding (endpoint or session split-brain). The refusal happens before any `kill` or `spawn` command is issued, preventing workers from starting in an inconsistent topology.
- **New: `diagnose` topology audit.** `team-agent diagnose --topology` (and the `--gate` variants) audits the live tmux topology against stored bindings and reports findings under six issue IDs: `stale_endpoint`, `session_mismatch`, `window_mismatch`, `pid_drift`, `pane_missing`, `socket_split_brain`. The output is machine-readable JSON for CI and operator tooling.

## 0.5.10

- **Fix: `send --to-name` to a live team with unattached leader now queues to offline mailbox (real-machine wiring).** In 0.5.9 the offline mailbox path was implemented but not wired into the third-party `send --to-name` resolution path — live-team sends to an unattached leader still returned a delivery error. The wiring is now in place: when the target team is live but the leader receiver is not attached, the message is written to the offline mailbox with `delivery_status: queued_until_leader_attach` and a stable `message_id`. When the leader attaches, the mailbox is replayed exactly once.
- **Fix: `attach-leader` accepts `--provider fake` for explicit stub-mode binding.** The `attach-leader` command now recognises `--provider fake` as a first-class option for e2e harness and test scenarios that use a fake-provider leader pane. Previously fake-provider bindings could only be triggered implicitly; the explicit flag makes harness setup deterministic.
- **Fix: tmux pane queries in `attach-leader` routed through `TmuxBackend` API (N16/CP-1).** All tmux operations in the attach path now go through `TmuxBackend::for_tmux_endpoint`, eliminating raw `Command::new("tmux")` invocations without socket scoping.
- **Fix: fake-provider pane TTY echo suppression prevents double-delivery.** When `attach-leader` binds a fake-provider pane running `/bin/cat`, the terminal driver's echo bit caused every injected token to appear twice in the pane capture. `attach-leader` now calls `stty -echo` on the pane's TTY device at bind time, ensuring exactly-once delivery semantics in test harnesses.

## 0.5.9

- **DX: `report_result` integrity warnings for unverified success claims.** When `report_result` is called with `status: success` but the attached tests field contains no executed evidence (all entries are `not_run`, scalar values, or missing descriptions), the coordinator now accepts the call but returns a structured `warnings` array instead of treating the claim as verified. Callers can distinguish a verified success from a best-effort claim without parsing prose.
- **DX: `--to-name` failure uses a three-tier refusal taxonomy.** Resolution failures now return one of three structured error kinds: `team_key_not_found` (lists available team keys and notes if a spec name was given instead of a team key), `leader_not_attached` (distinguishes whether the caller is the owner team or a third party), or `workspace_no_state` (the target workspace has no coordinator state). Each kind carries enough context to act on without a follow-up `status` call.
- **DX: offline mailbox — `send --to-name` queues to disk when leader is unattached.** When the named target's leader is not currently attached, the message is written to an offline mailbox (`queued_until_leader_attach`) rather than failing. When the leader attaches (via `attach-app-server-leader` or equivalent), queued messages are replayed exactly once in arrival order. The response includes `delivery_status: queued_until_leader_attach` so callers know the message is safe without polling.
- **New command: `team-agent leaders`.** Discovers all host-leader registry entries for the current machine and classifies each as `LIVE`, `STALE`, or `AMBIGUOUS`. Useful for diagnosing multi-team or multi-workspace setups where multiple leader sockets may be registered. `--json` returns the full registry schema.
- **New flag: `send --to-leader`.** Sends to the unique live leader on the current machine by short name, without requiring the full `--to-name workspace::team/leader` address. Refuses with a structured error if the leader is ambiguous or stale, directing the caller to use `team-agent leaders` to resolve.

## 0.5.8

- **DX: `status` stale detection sourced from physical liveness, not lifecycle state.** When a worker's tmux pane is dead, `status` now marks that worker `stale: true` with `stale_reason: "pane_dead"` derived from a physical liveness probe — not from the coordinator's own lifecycle bookkeeping. This prevents stale agents from appearing live in status output when the coordinator has not yet observed the pane exit.
- **DX: `status` exposes `current_task` and heartbeat as structured best-effort observation.** The status response now includes a `current_task` field (the task currently assigned to the worker) and a heartbeat timestamp for each agent entry. These are best-effort observations from the coordinator's view — not authority — and are marked as such so callers can distinguish coordinator knowledge from ground truth.
- **DX: `--to-name` failure attaches structured advisory candidates.** When a named-address send fails to resolve the target, the error response now includes an `advisory_candidates` list of reachable named addresses on the same socket, ranked by recency. This lets the caller see what names are actually live without running a separate `status` call.
- **DX: session all-gone recovery chain surfaces structured short-circuit hint.** When all workers in a session have exited and `diagnose` or `status` detects the all-gone state, the response now includes a structured `recovery_hint` that describes the recommended recovery path (e.g., `restart --allow-fresh`) along with the team and session context — condensing the triage steps a human or agent would otherwise have to run manually.
- **DX: recovery-originated task assignment carries structured confirmation marker.** When a worker accepts a task via a recovery path (rather than a normal assign), the task envelope now includes a `recovery_marker` field identifying the recovery origin. This lets the receiving worker log and surface the recovery context without parsing the message text prefix.

## 0.5.7

- **DX: `remove-agent` rejection lists all required flags at once with a copyable command.** When `remove-agent` is refused because the worker is still running or the agent spec still exists, the error now includes every flag needed to complete the operation (`--force`, `--from-spec`, etc.) in a single copyable command line. Previously the error named flags one-at-a-time, requiring multiple retries to discover the full set.
- **DX: `send` default human output condensed to one line.** The default (non-`--json`) `send` output is now a single status line that reflects the actual delivery outcome. Fields that are permanently `None` for a given send shape are omitted rather than printed as `null`. The `--json` envelope is fully compatible with prior releases.
- **DX: `send` reminder text matches actual delivery status.** The harness reminder appended after a send now describes what actually happened (delivered, blocked, queued) rather than using a generic template that could contradict the status line above it.

## 0.5.6

- **Fix: `report_result` attributes to the current message turn as the primary source.** When a worker calls `report_result`, the coordinator now looks up the worker's current in-flight message turn first. If the turn is open and matches the worker's `agent_id`, the result is attributed to that message — superseding the previous fallback-first behaviour that could attribute results to a stale prior delivery. The injected result simultaneously arms the turn's `turn_open` marker so the next result call for the same worker correctly recognises a fresh turn.
- **Fix: historical backfill is capped to messages delivered after the latest known result.** The fallback path (used when no current turn is in flight) no longer considers messages delivered before the last confirmed result. This prevents a post-restart worker from having its fresh result silently attributed to an old, already-resolved delivery from a prior session.
- **Fix: `delivered` semantics remain strict throughout.** A message is marked `delivered` only when physical delivery to the tmux pane succeeds. The current-turn attribution fix does not relax this invariant — attribution and delivery status are updated independently, so attribution to the current turn does not imply delivery success.

## 0.5.5

- **Fix: `send` accepted ≠ delivered — semantic split with `delivery_status` field.** The response envelope now carries a `delivery_status` field (`delivered` / `blocked` / `queued_pane_missing` / …) separate from the top-level `ok` / `status`. `accepted` means the message entered the queue; `delivered` means it reached the tmux target. Callers can now distinguish physical delivery from queue acceptance without parsing `reason`.
- **Fix: `--watch-result` observes initial delivery, not just result collection.** When a worker window is missing at send time, `--watch-result` no longer registers a result watcher before the message has been physically delivered. The response carries `"channel": "delivery_blocked"` and no `watch` key until delivery succeeds.
- **Fix: tmux target missing classified as recoverable `blocked`, not permanent failure.** `queued_pane_missing` is now a typed blocked status. The message stays in the queue and is replayed when `start-agent` repairs the missing window.
- **Fix: `start-agent` repair replays blocked messages with the same `message_id` (idempotent).** When a worker window is repaired, queued messages are redelivered using their original `message_id`. Replaying the same id a second time is a no-op — the coordinator deduplicates by id, so retry-safe callers receive exactly-once semantics.
- **Fix: leader notification delivery enforces socket boundary exclusivity.** Leader receiver delivery now requires that the target pane's tmux socket matches the recorded `leader_receiver` socket. Cross-server delivery (fallback to a pane on a different tmux server) is refused when a socket is on record, preventing silent delivery to the wrong server.
- **Fix: `fallback_pane` boundary enforced with loud refusal.** When a `fallback_pane` would cross to a different tmux server than the recorded socket, delivery is refused with a structured error rather than silently delivering to the wrong pane.
- **Fix: pending leader notifications replayed after `attach-leader` re-bind.** When a leader receiver is re-attached (via `attach-app-server-leader` or equivalent), any leader-bound messages that failed delivery while the receiver was absent are now replayed. `status` exposes these as `pending_leader_notifications` so operators can observe the replay queue before and after attachment.

## 0.5.4

- **Fix: Codex session identity crossbind — same-cwd multi-worker capture corrected.** When multiple Codex workers start in the same working directory, session attribution previously relied on recency and could assign a session to the wrong worker. Sessions are now attributed by reading the embedded `TEAM_AGENT_AGENT_ID` identity marker from the rollout transcript head. Real-machine acceptance: 8 same-cwd Codex workers each captured a distinct session, with `attribution_confidence: high` for all eight.
- **Fix: `restart` identity preflight and postflight checks.** Before spawning workers, `restart` verifies that each worker's stored `session_id` maps to a rollout transcript embedding that worker's own `agent_id`. A mismatch is refused with a structured `refused_session_identity_mismatch` response naming the affected worker, the stored session UUID, and the embedded identity. After spawning, a postflight check confirms the resumed transcript's embedded identity matches. Both checks surface `identity_ok` / `embedded_agent_id` fields in restart event logs.
- **Fix: `restart --allow-fresh` clears poisoned Codex tuple atomically.** When a worker is decided `fresh_start` due to an identity mismatch, both the root and team-scoped `session_id` / `rollout_path` fields are now cleared before the fresh process is spawned. Previously, the poisoned tuple persisted in state and `diagnose` continued to report `session_identity_mismatch` even after a successful fresh start.
- **Fix: `diagnose` and `status` expose session identity mismatch.** When a crossbind is detected, `diagnose` exits with code 1 and reports `issue: session_identity_mismatch:<worker_id>` with the `expected_agent_id`, `embedded_agent_id`, poisoned session UUID, and a remediation hint (`restart --allow-fresh`). `status` surfaces the same poisoned tuple fields for operator visibility.

## 0.5.3 (Windows-native, Preview)

- **Windows-native transport (`--backend conpty`) real-machine surface.** Full end-to-end delivery on native Windows via ConPTY + named-pipe shim. `team-agent quick-start --backend conpty --team <name>` spawns the coordinator daemon, which owns the `windows-shim.exe` process for the (workspace, team) tuple. `team-agent send <agent> "<msg>"` returns `ok=true` with `message_status: "accepted"` and a `message_id`. `shutdown` reaps the shim via `platform::process::terminate_pid` and emits `conpty_shim` audit action. **Real-machine six-check on Windows 10.0.26200 (batch9-final = 81a360c): 5/6 PASS + 1/6 partial** (`peek` needs the coord daemon's shim connection which CLI processes can't share yet — a follow-up refinement).
- **Packaging still declares Windows as `PreviewCompileOnly`, NOT Native.** Constraint from Batch 7-9 gate reports: promotion to `Native` requires 6/6 real-machine PASS. `peek`'s partial status blocks that promotion; the 0.5.3 shipping surface is honest about being a Preview.
- **Subscription-provider gate deferred.** Windows real-machine `codex` (`codex-cli 0.120.0`) and `claude` (`2.1.170 Claude Code`) are installed but not authenticated on the SSH host. Real-provider `send`+`report_result` round-trip verification requires operator login; documented as "待用户" per leader constraint.
- **Bug: F4 (Phase 1b shim client-reuse race) fixed.** `windows-shim.exe`'s accept loop now treats `ERROR_PIPE_CONNECTED (0x80070217)` as success and calls `FlushFileBuffers` + `DisconnectNamedPipe` before recreating the pipe instance. Fixes the "shim dies after first Hello disconnect" symptom.
- **Bug: F5 coordinator daemon on Windows no longer falls back to tmux.** `run_daemon` derives `team_key` from `--team` CLI arg (Batch 9) or `state.active_team_key` fallback (Batch 7). Enables the daemon to build a `ConPtyBackend` instead of the tmux-fallback path that broke every MCP-facing operation.
- **Bug: F6 `state.transport.shim` block preserved across merges.** `state::persist::apply_persist_merge_contract` now calls `preserve_transport_shim(incoming, latest)`. Fixes the "shim block silently dropped by downstream state saves" symptom.
- **Bug: F7 daemon-shim coexistence gap fixed.** Shim ownership moved from `quick-start` (one-shot) to `coordinator::conpty_shim::ensure_shim_running` (daemon-owned). Windows shim + coord daemon spawns now set `DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB` creation flags so both truly outlive their SSH-parent process trees.
- **Bug: F8 `quick-start` seed-state ordering fixed.** Coordinator daemon now receives `--team <name>` on its CLI (via `start_coordinator_with_team`), so `quick-start` no longer needs to pre-seed `state.active_team_key`. Fixes the "existing runtime, use restart" branch triggering on fresh Windows quick-start.
- **RED-first contracts locked.** 8 RED tests across Batches 6-9 guard the shim reuse race, the state-merge preserve, the coordinator ownership shape, the reconnect API, the C-3 stale event family, the detached-process spawn flag, the launch-flow seed-state absence, and the coordinator `--team` argument forwarding.
- **CR anchors held.** C-1 (no silent tmux fallback), C-3 (typed stale events for shim death), C-4 (sha256 CI==Remote reconciliation), C-6 (`platform.terminate_force_only` audit event) all preserved and real-machine verified.

## 0.5.2

- **Added: `--backend conpty` transport for Windows-native ConPTY sessions.** A new `--backend` flag lets you explicitly select the transport backend: `tmux` (default, unchanged behaviour) or `conpty` (Windows ConPTY via named pipe). The full chain ships: a portable named-pipe control protocol (`conpty-transport`), a ConPTY shim binary (`win-conpty-phase0`), and a ConPTY backend in the coordinator (`conpty` module). The factory (`transport_factory`) assembles the right backend from persisted state at startup; on non-Windows hosts it returns a typed `MuxUnavailable` rather than silently falling back. Covered by factory guard suite (C-1/C-4/C-5/C-6), pipe-token persistence guard, and ConPTY end-to-end fake-worker tests.
- **Added: `attach-app-server-leader` subcommand for app-server leader hosting.** Codex app-server sessions can now act as the Team Agent leader host. The new subcommand wires a live Codex app-server pane as the leader receiver, writing the transport-kind tuple atomically and advancing the epoch. MUST-12 is updated: delivery paths are read-only with respect to ownership; the sole ownership-mutation entry point is the explicit `attach-app-server-leader` CLI path.

**Note on CI baseline:** The historically-known red test `leader_bound_delivery_must_target_bound_leader_pane_not_missing_leader_window` was absent from the merged integration run (0 failures in --tests). CI hermetic run will confirm whether it remains absent or resurfaces; result will be noted in the release report.

## 0.5.1

- **Added: `send --to-name` resolves stable workspace/team/agent or leader names to the current live pane.** Routes a message to a live tmux pane by stable name (`<workspace>::<team>/<agent>` or `leader`) without needing to look up the pane ID. The MVP assumes a trusted local caller; no auth gate is applied. Design includes 7 architectural constraints and is covered by 13 unit tests; 12/12 real-machine send scenarios passed.

## 0.5.0

This release completes a six-phase internal refactor that was carried out entirely behind the existing public API surface. Every gate (Phase A–F + 12-item subscription gate + leader gate) passed before shipping.

**Six-phase refactor summary**

- **Phase A — Lifecycle transaction lock.** Coordinator state transitions (start/stop/restart) are now serialized through an explicit lock, eliminating the class of races where two concurrent operations would corrupt worker state.
- **Phase B — Persist merge contract contraction.** The persistence layer's merge surface was narrowed: callers can no longer accidentally clobber in-flight state by passing a partial struct. The contract is now a typed diff rather than a full replacement.
- **Phase C — Scanner split.** Provider session detection was split into per-provider scanner modules (Claude, Codex, Copilot). Each scanner owns its detection heuristics; the coordinator no longer carries interleaved provider-specific branches.
- **Phase D — Provider wire single-source.** All provider launch strings (binary names, env vars, session-id flags) are now defined in one place and injected at wire-up time. Duplicate definitions across start/restart/health paths have been removed.
- **Phase E — Abnormal step modularization.** The "abnormal tick" path (provider died unexpectedly) is now a standalone step module with its own entry/exit contract, making it independently testable and easier to extend.
- **Phase F — Abnormal-exit transcript-error single gate + recency + CLI 2.1.181 assistant-shape adaptation.** Detecting that a provider exited abnormally (vs. graceful stop) now goes through a single gate that checks transcript recency and is adapted to the Claude CLI 2.1.181 `assistant`-role message shape.

**Bug fixes**

- **Fixed: `doctor` failed to parse paths containing spaces.** The `doctor` subcommand now correctly tokenises space-embedded paths, preventing false-negative health checks on non-standard install locations.
- **Fixed: `reset` spawn failure is now fail-closed.** Previously, if a coordinator failed to spawn during `reset`, ownership was silently dropped. It now hard-fails and leaves the team in a safe stopped state.
- **Fixed: `restart` correctly rehydrates worker roles.** After a `restart`, workers that had a custom `--role` are now restored to that role instead of falling back to the default.
- **Fixed: `send --pane` argument parsing regression (introduced in 0.3.26).** Pane targeting was silently ignored after an internal refactor; this is now restored.

**MCP-CYCLE shape baseline**

The strict MCP-CYCLE shape is a known baseline as of 0.4.10. The functional PASS evidence chain (inbox → event → collect → notify) is complete and has not regressed in this release.

## 0.4.11

- **Fixed: starting a worker after a failed stop no longer opens a duplicate window.** If `stop` fails, Team Agent now refuses to `start` the same worker until the stop completes, preventing a second window from opening alongside the stale one.
- **Fixed: each `team-agent claude` launch now gets its own independent session.** Previously, a second launch could attach to an existing session instead of starting fresh; each invocation now creates a distinct session.
- **Improved: the generic teammate system prompt is leaner.** The runtime contract section was trimmed from 30 lines to 16, keeping only the essential MCP communication rules and making it easier for teammates to reach the key requirement: all replies must go through MCP tools.

## 0.4.10

- **Added: workers can now run at a configurable effort level.** Set `effort:` in a role's section of `TEAM.md` or the role document, and Team Agent passes the right flag to the provider. Supported values follow the provider's own effort scale.
- **Improved: worker lifecycle now tracks five distinct runtime states.** The new `WorkerRuntimeState` enum — `Pending`, `Starting`, `Running`, `Stopping`, `Stopped` — gives the coordinator and status commands a precise view of where each worker is in its lifecycle, replacing the previous boolean running/stopped split.
- **Improved: foreground workers now run in their own process group.** Phase 1 of the foreground process-group work launches each worker in a dedicated pgrp, so signals and cleanup target the right processes and do not accidentally affect the leader.
- **Fixed: `CLAUDE_EFFORT` is now scrubbed from the worker environment.** The env-export path previously could re-introduce variables that had already been unset; the scrub now runs after the full environment is assembled, so effort and other control variables do not leak into worker subprocesses.

## 0.4.9

- **Fixed: Claude environment variables no longer leak into spawned subprocesses.** The leader launcher now unsets all `CLAUDE_CODE_*` variables before starting workers, covering both the managed tmux path and the shell wrapper path. The ExecProvider in-tmux path also clears the Claude environment block, and the removal order is corrected to run after `envs()` is called — closing the leak that caused Claude workers to inherit the leader's session environment.
- **Fixed: E2E tests no longer leave coordinator processes running after a test completes.** `TestWorkspace::Drop` now precisely cleans up coordinator processes, preventing port/socket conflicts between test runs.

## 0.4.8

- **Fixed: Claude workers now start with a clean session, never inheriting the leader's session ID.** Previously, spawning a Claude worker could accidentally reuse the leader's Claude Code session environment, causing the worker to capture the leader's transcript instead of its own. Claude workers now launch in a fully isolated environment with all session-related variables cleared.
- **Fixed: `restart` now reliably resumes workers that had existing conversations.** A worker that had chatted before a shutdown is now brought back with its full context. A never-used worker (no transcript, no interaction) is correctly started fresh — no `--allow-fresh` flag required.
- **Fixed: session capture state is now set atomically with the session tuple.** The capture state and session ID are now written together, preventing a window where one was set but the other was not, which could cause misrouted messages.
- **Fixed: `reset` now clears the worker's spawn epoch**, so a restarted worker cannot accidentally be matched against stale spawn records from a previous lifecycle.
- **Fixed: the `transcript-ready` state machine is now consistent.** Workers only transition to the ready state once their transcript file is actually present and writable, preventing premature delivery attempts.
- **Fixed: status now rejects ambiguous multi-team targets.** If `--workspace` matches more than one team, `status` now returns `ok: false` with `reason: team_target_ambiguous` instead of silently picking one.
- **Fixed: `start-agent` now clears the fresh tuple and guards against pending mismatches** when launching a worker that previously existed, preventing stale state from leaking into the new lifecycle.
- **Fixed: Claude child/team environment is fully cleaned on worker spawn.** All `CLAUDE_CODE_*` and team-scoped environment variables are unset before launching a Claude worker, closing the root cause of session bleed-through.

## 0.4.7

- **Improved: message delivery and provider wiring are now more reliable.** Provider-specific logic is unified in one place, so fixes and improvements apply consistently across Claude, Codex, Copilot, and Gemini. A bug where GeminiCli and Fake providers missed some delivery updates is now fixed.
- **Improved: `status --json` output is now compact by default.** The default output shows 7 top-level fields and 4 per-agent fields — just what you need at a glance. Use `status --detail` to get the full diagnostic view with all coordinator and message fields.
- **Added: `status` now reports a `ready` / `not_ready` summary.** A single field tells you whether the team is ready to work and, if not, lists the reasons why (for example, workers not yet spawned).
- **Improved: provider adapters are now split into per-provider files.** Claude, Codex, Copilot, and Fake adapters each live in their own file, making the codebase easier to navigate and extend.

## 0.3.28

- **Improved: teammate windows now use one layout manager.** Starting, adding, removing, and restarting teammates now share the same layout rules, so panes are placed more predictably and new layout changes do not need to be reimplemented in several places.
- **Fixed: pasted messages no longer rely on the old grace fallback path.** Team Agent now waits for the real submit signal instead of treating a briefly visible pasted token as good enough, which makes delivery confirmation stricter and more reliable.
- **Fixed: Copilot teammates keep the expected launch flags.** Copilot workers now preserve the intended bypass settings through the unified layout and launch path.

## 0.3.27

- **Improved: message delivery now uses one consistent path.** Team Agent no longer has a separate side path for one kind of pasted message, so delivery checks behave the same way across providers and avoid branch-specific surprises.
- **Fixed: leader delivery now verifies the real leader pane before sending.** This prevents rare cases where the system could mistake a teammate window for the leader and send messages back into the wrong place.
- **Fixed: Copilot teammates keep the expected bypass flags during launch and delivery checks.** Teams using Copilot now preserve the intended startup flags instead of drifting into a stricter or inconsistent prompt flow.

## 0.3.26

- **Fixed: on a fresh Mac, the `team-agent` command was not found after install.** The installer now places it in a directory already on your `PATH`, so it works immediately.
- **Fixed: shutting down a team could close the leader terminal.** Shutdown now only closes worker windows and leaves the leader intact.
- **Fixed: starting a new teammate could steal the leader terminal focus.** New workers now open in the background.
- **Fixed: in rare cases the framework could mistake a worker window for the leader, causing messages to loop back.** The framework now refuses to rebind the leader to a registered worker pane.
- **Improved: message delivery diagnostics.** When delivery is retried, the framework now logs what it saw on screen, making it easier to diagnose delivery issues. It also uses the proven token-consumption gate for the Codex paste-prompt path, so submit verification is more reliable.
- **Added: send messages directly to any tmux pane with `team-agent send --pane`.** This works across teams for cross-team communication.

## 0.3.25

- **Fixed: adding a teammate to a running team could leave it unusable and impossible to remove.** In some cases, add said the teammate already existed while remove said it was unknown, because the two commands were reading different copies of the team record. They now use the same record, so add, re-add, and remove agree with each other. A failed add no longer leaves a half-created teammate behind.
- **Fixed: a new teammate added to a running team might not receive messages.** The first message could land in the new teammate's input box without being submitted. Team Agent now verifies that the message is submitted and the teammate starts working.
- **Fixed: a new teammate could be opened on top of an existing teammate's window.** Adding a teammate used to split into another teammate's window in some cases. New teammates now always get their own window.
- **Fixed: an idle teammate could be wrongly shown as busy or stuck.** Older versions guessed busy or idle state from screen text, which could be fooled by leftover text from a completed task. Team Agent now uses the actual conversation record to decide whether a teammate is working or idle.
- **Fixed: a misleading "has blockers" warning right after install.** The installer self-check could run doctor in an empty folder and mistake "no project here" for a real blocker. It now separates real problems from an empty-folder check.

## 0.3.24

- **Fixed: after pasting text into a teammate's input box, pressing Enter could sometimes do nothing and the message was not actually sent.** Previously, Team Agent could paste the text and press Enter immediately, before the pasted content had fully appeared in the teammate's interface. That left the message sitting in the input box instead of sending it. Team Agent now waits until the pasted content is visible before pressing Enter, so pasted messages are delivered reliably.
- **More reliable message delivery and team bookkeeping.** Team Agent is steadier when a team is closed and reopened, when multiple teams share the same folder, or when windows move around. Message addressing and team state records now line up more consistently, reducing edge-case delivery failures.

## 0.3.23

- **Fixed: closing a team and reopening it could lose a teammate's conversation, forcing a fresh start.** Previously, after you shut a team down and restarted it, a teammate that had already been chatting could be wrongly judged as "nothing to resume" — even though its full conversation history was safely saved on disk. You were then pushed to start that teammate over from scratch, losing its context. Now the system recognizes the saved conversation and brings the teammate back where it left off, so a normal close-and-reopen keeps everyone's context.
- **Added guidance for running a team inside a team.** When you ask a teammate to start its own nested team, there's now a clear in-app guide covering where the child team should live (its own folder, never the parent's), how the parent and child talk to each other, and an important safety rule: a child team must never shut down the folder the main team is running in.

## 0.3.22

- **More reliable message delivery, especially when something goes wrong with one message.** Previously, a single problem message — one whose destination had gone away, or that couldn't be confirmed as delivered — could quietly hold up the whole batch of pending messages behind it, so other teammates' messages stopped arriving too. Now each message is handled on its own: one bad message is set aside and reported, and everything else keeps flowing. The system also double-checks that a message actually landed on the recipient's screen before calling it delivered, and if a teammate's window has moved, it finds the new location instead of sending into a dead one. The result is that normal team chatter keeps moving even when one delivery hits trouble.

## 0.3.21

- **Fixed: messages from a teammate could get stuck and never reach the lead.** Previously, if a teammate's message happened to contain certain common words, the system could mistake it for a "crossed-wires" session and hold the message back instead of delivering it. Now the system reliably tells apart a genuine session problem from ordinary chat, so normal messages no longer get blocked — and if a real session problem does happen, it now corrects itself automatically instead of staying stuck.

## 0.3.20

- **Fixed: closing, restarting, or adding/removing teammates could fail on teams opened a certain way.** If you connected to a team using a custom setup, these management commands used to error out and couldn't find the right window. They now work reliably no matter how the team was opened.
- **Fixed: restarting a team would sometimes hang, claim the team was gone, and quit on its own.** On those same custom setups, a restart could wrongly decide the team "no longer exists" and give up halfway, even though the team was running fine. Restart now finds the team correctly and no longer bails out by mistake.

## 0.3.19

- **Fixed: reconnecting to a team could fail and not find the lead's window.** In some cases, rejoining a team failed because it remembered the wrong place to connect. It now finds the right place automatically and remembers it, so reconnecting works on the first try.
- **Improved: a misplaced startup option now gives you a clear message.** If you put a team's startup option in the wrong spot, it used to be silently ignored, leaving you guessing. Now it tells you right in the terminal exactly what's wrong instead of quietly dropping it.

## 0.3.18

- **Fresh teams created with `team-agent quick-start` are now correctly managed-topology by default again** (0.3.17 regression fix): the `is_external_leader` topology marker is now written explicitly on team creation (`false` for `quick-start`, `true` only for `--external-leader` opt-in or external attach), and every consumer (status, lifecycle, shutdown) reads it through a single helper. A missing marker is consistently interpreted as the managed default everywhere, so 0.3.17 teams could mis-classify themselves and `team-agent status` could falsely show ready when the managed leader receiver hadn't attached yet — both fixed. Managed teams now report a `degraded` / not-attached status when the leader receiver is missing, instead of silently saying ready.
- **`team-agent reset-agent --discard-session` actually starts a fresh worker context now**: previously a discard could leave a stale provider session id behind because the save path backfilled it from an in-flight capture. The save path is now tombstone-aware (it does not backfill a session after a discard), the next launch reports `start_mode = Fresh` with a new `session_id`, and the JSON output now carries structured `start_mode` / `discarded` / `new_session_id` so operators can verify the reset actually took.

## 0.3.17

- **`team-agent attach-leader` finds the leader pane on the first try in multi-team workspaces**: `--team` is now threaded through the lifecycle command port into the attach path, the attach logic selects team-scoped state and probes the tmux endpoint recorded in `leader_receiver.tmux_socket` / `tmux_socket` before falling back to the workspace default socket, and the endpoint that actually produced the pane is persisted back so subsequent attaches go straight to it. When the leader pane cannot be located, the error message now lists every endpoint that was searched instead of failing opaquely.
- **`--external-leader` opt-out is now fully wired** for `team-agent codex` / `claude` / `copilot`: the flag is recognised at the managed-launcher entry, persisted on the team as `is_external_leader = true`, suppresses the managed `:leader` window creation, and is honored across dispatch / restart / status. CLI usage is clear about putting `--external-leader` before any `--` provider passthrough separator, and contracts now cover the no-tmux / real-shape paths.

## 0.3.16

- **`team-agent <provider>` is now structurally unkillable from your terminal**: managed launchers (`team-agent codex`, `team-agent claude`, `team-agent copilot`) now create the leader provider process **inside** the team's tmux session and attach your terminal to it as a tmux client. Closing the terminal — or even `kill`-ing it from outside — only detaches the client; the leader provider and the rest of the team keep running. Same semantic as `tmux new-session -t ...` but with no manual tmux invocation. Status output, the team-agent skill, and `attach-leader` output all carry the `:leader` window pointer so re-attaching from anywhere is one command.
- **`--external-leader` opt-out keeps the old topology** for users who already drive the leader from their own terminal stack: pass `--external-leader` to `team-agent codex` / `claude` / `copilot` and the launcher behaves like before — the leader provider stays on the terminal you started it from, and the framework only treats it as the leader (no managed-session take-over). `state.is_external_leader` carries the choice forward through dispatch / restart / status; nested teams keep separate is_external_leader values so a parent and child team can each use the topology that fits.
- **`team-agent shutdown` no longer reports a false `partial`** when the coordinator hits a "late success" race (it finished cleanup just after the shutdown timer started reporting). The shutdown result classifier now folds the late-success outcome into the success bucket — the JSON / `lifecycle.shutdown` event now say `ok` when the coordinator did in fact stop cleanly.

## 0.3.15

- **Adaptive layout is on by default**: `team-agent quick-start` now lays out worker windows automatically — up to 3 panes per window (332 split for 8 workers becomes 3+3+2), agents added or restarted later land in the same adaptive layout instead of arriving as orphan windows, and the leader pane is never touched. The whole team shares one tmux socket and one window tree, so opening a second team in the same workspace doesn't fight the first.
- **`report_result` is now delivered to the leader even when the worker's MCP channel is down**: a worker that finishes after losing its MCP session no longer leaves the leader staring at an apparently-stuck worker. The runtime now records the final result through a leader-side fallback delivery path (`team-agent collect` continues to be the authoritative state-update path) and surfaces it with two new diagnostic subcommands and a single noisy audit event so missing report_results stop being silent. `team-agent diagnose` will point at the fallback record when MCP delivery was lost.
- **Verified RS recovery runbook is now a Team Agent skill reference**: `skills/team-agent/references/recovery-runbook.md` documents the supported recovery moves (Transport closed, leader pane re-attach, coordinator restart, etc.) for both human operators and Team Agent leaders. The skill description points at it so the runbook gets pulled in automatically when symptoms match.
- **`team-agent add-agent` no longer dead-locks or leaves a ghost role**: the runtime-state path is now the single source of truth for add/start-agent (no second-source write that could go stale), and a failure mid-add cleanly rolls back instead of leaving an agent record without a launched session.
- **`team-agent restart --allow-fresh` is no longer sticky across restarts**: a fresh session id is now persisted as the new expected session id, so the next restart resumes against the new session instead of asking for `--allow-fresh` again every cycle.

## 0.3.14

- **Copilot leader trust prompt is now actually auto-answered** in `team-agent copilot` interactive sessions: the trust-prompt handler that already existed in the worker tick is now also wired into the leader passthrough path on the current `TMUX_PANE`, so a fresh `team-agent copilot` boot no longer parks on `Confirm folder trust / Do you trust the files in this folder?` — it advances to ready on its own (0.3.13 changelog claim is now actually delivered).
- **`team-agent shutdown` JSON / event result is honest about what got killed**: bare shutdown now performs the shared-socket tail cleanup BEFORE computing the report, and the report includes `killed_sessions` / `spared_sessions` for the shared socket. Previously the JSON/event was computed before the cleanup step ran, so `ok: false, status: partial` could be reported even after the socket had been fully cleaned (0.3.13 changelog claim now actually delivered for the bare path).
- **Last remaining owner-attribution corner closed**: the seventh seed point (`lifecycle/launch.rs:3704-3758 seed_launched_owner_from_env`) previously defaulted to `codex` when `TMUX_PANE` was set but no explicit `TEAM_AGENT_LEADER_PROVIDER` env was passed, masking the 0.3.13 E22 fallback. Codex default removed; the seed now uses only the explicit env or attributes the caller pane via the existing `leader::attribute_pane_provider()` (and leaves owner/receiver unset rather than guessing). A `team-agent copilot` leader started from a tmux pane now writes `team_owner.provider = copilot` end-to-end.
- **`team-agent restart` no longer brings up a zombie session under a refused-resume worker**: the restart entry path now treats refused-resume as a single-worker failure and isolates it from the rest of the team (G1 regression for the resume-atomicity contract); honest exit codes and per-worker failure events keep working alongside it.

## 0.3.13

- **Copilot is now end-to-end usable** as both a leader and a worker provider:
  - The Copilot startup `Confirm folder trust / Do you trust the files in this folder?` prompt is recognised and auto-confirmed by the framework, so a fresh Copilot leader/worker boots all the way to ready instead of staying parked on the trust screen.
  - The leader's owner / receiver attribution is correct under a Copilot leader — previously `leader.provider=copilot` but `leader_receiver.provider=codex` / `team_owner.provider=codex` because the quick-start seed path defaulted to `codex` when the launcher couldn't observe the leader yet. The unified attribution path (E22) now covers this sixth call site so the seeded receiver/owner provider matches the real leader provider.
  - `team-agent shutdown` on a Copilot-led team no longer misidentifies the leader pane — the rediscovery path that already understood codex/claude leaders now also understands `copilot`, so bare shutdown reliably spares the leader instead of killing it.
- **`team-agent restart` no longer takes the whole team down when one worker can't resume**: the spawn loop now isolates per-worker failures — a worker whose resume fails is marked failed and the other workers continue. `restart` exit code now reports `partial` when some workers came up and some didn't, instead of a single all-or-nothing `ok`/`fail`. A single failed `--resume` no longer kills the shared tmux session and starves the next spawn.
- **Nested team state is preserved on merge**: when a child team launches inside a workspace that already hosts a team, the parent team's `teams` map is preserved through the launched-state merge instead of being overwritten. A user-supplied `owner_team_id` is now ignored with a warning rather than silently honoured, so it cannot point a child team at the wrong owner.
- **Honest exit codes in two more places**: a `team-agent shutdown` against a workspace whose coordinator was already absent now reports `ok` cleanly instead of falsely reporting `partial`; `remove-agent` and friends now return `ok: false` envelopes on Refused outcomes instead of returning `ok: true` for a no-op.

## 0.3.12

- **Coordinator now detaches from the launching terminal**: the coordinator daemon process is spawned with `setsid` so it becomes its own session/process-group leader instead of inheriting the launcher's. Closing the terminal that ran `team-agent quick-start` (or disconnecting an SSH session) no longer sends `SIGHUP` to the coordinator and no longer kills it as a side effect — common cause of "coordinator died after I closed the window" on WSL/SSH workflows.

## 0.3.11

- **Message delivery now surfaces a degraded status when the coordinator is not alive**: `team-agent send` (and the internal MCP send path) previously returned `accepted` even when the coordinator was dead, leaving messages silently stuck. The send path now returns an explicit degraded status instead of falsely reporting acceptance, so the leader can tell immediately that the coordinator needs attention rather than waiting on a delivery that will never happen.
- **Coordinator crashes now leave a durable post-mortem marker**: a panic inside the coordinator tick is now caught and written to `coordinator.tick_panic` with the captured backtrace, so `team-agent diagnose` and on-disk inspection can see where the coordinator died instead of finding only an absent process. Combined with the 0.3.10 "no silent self-exit" change, every coordinator failure mode now produces an evidence trail.

## 0.3.10

- **`team-agent restart` no longer resurrects dead worker sessions (#264, E20)**: the resume gate was only running a transcript-existence check for `codex` workers — `claude`, `claude_code`, and `copilot` workers were promoted to `Resumed` purely on the presence of a stored `session_id`, even when the provider had no live transcript to resume against, producing a zombie window that looked alive but was attached to nothing. The transcript-existence check now runs for every provider that has a known transcript root, so a stale session id falls through to refused-or-fresh-by-policy instead of being silently honored.
- **Restart readiness gate (E20 C②)**: after relaunch, `restart` now waits for each worker to reach a ready state before reporting the team restart as complete; partial relaunches no longer silently look successful while leaving workers stuck mid-startup.
- **Coordinator no longer silently self-exits** on transient errors and **messages no longer silently disappear** in delivery race conditions — both paths now surface failures through the event log instead of swallowing them.
- **`--dangerously-bypass-approvals-and-sandbox` / `--dangerously-skip-permissions` inheritance is correct for internal MCP tools (#232)**: when the leader is started with a bypass flag, internal Team Agent MCP tools (orchestrator send/result/etc.) inherit the bypass correctly so they no longer trigger approval prompts that the user already opted out of.
- **`team-agent shutdown` under a Copilot-launched leader no longer kills the leader window**: the leader-pane rediscovery path now recognises `copilot` as a valid leader command (it previously only looked for `codex`/`claude`), so the shutdown-protection extension correctly identifies and spares the Copilot leader.

## 0.3.9

- **`team-agent restart` standard usage actually works (RED-2-STILL, P0 hotfix)**: the restart entry gate now resolves the team workspace through `canonical_run_workspace` before checking for a spec, so the documented form `team-agent restart .` (or `team-agent restart <workspace>`) finds the spec under `.team/runtime/<team_key>/` instead of falsely reporting "no spec" because it was looking at the raw workspace argument. The second-layer guard from 0.3.8 (067f78f) is preserved and still catches deeper misses.
- **`team-agent copilot` is now a first-class entry command**: `team-agent copilot [args...]` launches or attaches a tmux-managed Copilot leader the same way `team-agent codex` / `team-agent claude` do; the provider mapping, help text, and candidate-list now surface Copilot. Copilot leader processes are also started with `COPILOT_DISABLE_TERMINAL_TITLE=1` so the leader pane's tmux/terminal title stays stable instead of being repeatedly overwritten by Copilot.
- **Task results no longer double-deliver to the leader**: `report_result` previously took both a direct-inject path AND the normal delivery path, so a leader could see the same completion reported twice. The direct-inject path is now gated to deliver-failure only (`if !outcome.ok`), so a successful result is delivered exactly once via the normal path.

## 0.3.8

- **Shutdown safety (E12, P0)**: a bare `team-agent shutdown` now spares the leader pane by reading the state.json leader anchor and gating shared-socket `kill_server` — closing a three-time recurrence where shutdown would kill the leader window itself. The runtime now refuses to issue a server-wide kill against a socket carrying a registered leader anchor for any team.
- **Copilot end-to-end is now actually usable** (three pieces together):
  - `npx @team-agent/installer install` now installs the `team-agent` skill into the Copilot skill directory by delegating to a single canonical Rust path (`team-agent install-skill`); JS-side install code is gone — one source of truth, no double-install drift.
  - Copilot worker session attribution is correct under restart: when a worker has an `expected_session_id`, the runtime point-queries the `~/.copilot/session-store.db` sqlite by id (sessions.id == expected) instead of grabbing the latest-by-cwd row, so a worker no longer accidentally inherits the leader's Copilot session when both share the same cwd. When `expected_session_id` is unset, the runtime refuses to fall back to "latest at cwd" — it returns empty rather than promote a session that could belong to anyone.
  - Copilot leader / worker provider binding no longer crosses streams under leader + worker started in the same workspace.
- **Restart spec gate (RED-2, P0)**: `team-agent restart` now reads the runtime spec from `selected.spec_path` (the read-order B canonical path under `.team/runtime/<team_key>/`) instead of the user-visible workspace directory — so restart correctly finds the spec even when the user-visible directory was never populated, and behaves the same as quick-start about where the team spec lives.
- **`team-agent attach-leader`** is wired and surfaces the canonical attach command in human-readable output; `quick-start` ready output now includes the `attach_commands` table so attaching the leader pane does not require digging into runtime state.
- **Leader pane env preflight (RED-4 batch)**: a stale or invalid `TMUX_PANE` env coming into quick-start/restart is now caught at entry — empty pane probe output, absent env, invalid pane references are handled in turn; transient unknowns are degraded rather than promoted to fatal; warnings are persisted into team logs for after-the-fact diagnosis.
- Multi-socket transport probe: the tmux backend now scans all standard socket roots (`/tmp/tmux-<uid>`, `$TMPDIR/tmux-<uid>`) instead of a single hard-coded `/tmp` root, so workspaces using a non-default `TMPDIR` can be located.

## 0.3.7

- Runtime team spec is now single-sourced under `.team/runtime/<team_key>/` instead of being copied into user-visible workspace paths; `team-agent restart` rebuilds the runtime spec from your role docs each time (so edits to `agents/<role>.md` take effect on restart without manual regen), and `team-agent add-agent` no longer copies the role file into the platform directory — fixes a self-truncation bug where add-agent would zero out the source role file.
- Claude worker session attribution is now reliable for interactive workers (primary path verifies against the provider's project transcript; a fallback path covers the case where the transcript hasn't landed yet); `team-agent restart` with a worker that has no stored session id now refuses by default rather than silently spawning a blank worker — pass `--allow-fresh` only when you explicitly accept a fresh context.
- `npx @team-agent/installer install` now also installs the `team-agent` skill for Copilot, so a Copilot leader can actually use Team Agent skills after install (was missing before); CLI error-path guidance is unified across commands to the three-line `ERROR / ACTION / LOG` form.
- Coordinator tick degraded-monitor pattern (N36 face decouple): runtime-prompts / sync-agent-health / runtime captures each catch their own errors, emit a `*.failed` event, and continue — so a single capture failure no longer kills the whole tick or blocks delivery. `provider.classify.unsupported` emits at most once per check_key state-change (P4 dedup) instead of looping.
- Status `runtime` block: `team-agent status --json` now carries `runtime: { coordinator: { ok }, undelivered, hint? }`. `hint` only appears when the coordinator is down AND there is an undelivered backlog (anti-nag).
- Lifecycle quick-start validates the active leader pane env at entry; a stale `TMUX_PANE` pointing at a Dead pane now fails closed with the N38 three-line `ERROR / ACTION / LOG` form instead of silently retargeting.
- Leader terminal protection (B5) cross-socket coverage: protected-pane extension now reads three sources (session-prefix scan + `state.json` leader anchor + cross-socket query via the user's tmux endpoint), so leader panes on the user's default tmux socket survive workspace-socket shutdown.
- COPILOT v2 phase-1: argv + windowtitle on launch (`Q4 P0`); MCP residual scan + sqlite session capture + BYOK env wiring; `caps.fork=false` is an honest `CapabilityUnsupported` refusal (no silent fresh-spawn fallback); per-worker model override via role `model:`.
- Doctor legacy compatibility: a legacy `team_invalid` spec no longer hard-errors `doctor`; it reports a degraded status row and lets diagnosis continue.
- Add-agent / remove-agent / start-agent semantic distinction documented in SKILL.md (runtime add = `add-agent` one command, do not shutdown/restart to add a worker); subscription-tier `team-agent profile init` prelude added; private tmux socket + `attach_commands` documented; provider capability matrix table covers claude/codex/copilot/gemini_cli/fake.
- B-2 ownership: 2 weak-locked black-box contracts left intentionally pending in `tests/`, tracked for the next fixup batch.

## 0.3.6

- Hotfix: Linux x64 binary was built against the runner's glibc 2.39, leaving it unusable on every distro shipping older glibc (Ubuntu 22.04 / 20.04, Debian 12, WSL defaults, etc.). The release pipeline now targets `x86_64-unknown-linux-musl` with full static linking — no GLIBC_ version symbols and runs on any modern Linux. Inherits the same fix for Linux users on 0.3.0 → 0.3.5 (all earlier `cli-linux-x64` packages were affected; upgrade is required to run on Linux).
- Release pipeline: pre-publish assertion that the Linux artifact is statically linked AND carries zero `GLIBC_` version symbols (reverting the target back to `linux-gnu` will trip the gate before any package reaches npm).
- Installer: `npx @team-agent/installer install` now runs a `team-agent --version` post-install smoke and exits non-zero with a three-line `ERROR/ACTION/LOG` diagnostic when the freshly installed binary fails to load — catches loader-level failures (glibc mismatch, cpu mismatch, corrupted download) at install time instead of on first use.
- CI: workflow checkout actions bumped to `v5` (no behavior change).
- Re-includes ef7ab3d's permission-tier downgrade real-machine coverage.

## 0.3.5

- Faithful-port fixes vs Python 0.2.11 (#264 D1-D9): codex `developer_instructions` triple escaping, MCP `tool_timeout_sec=600`, profile `--profile`/`codex_config` injection, worker `TEAM_AGENT_ID` env, fresh-launch cwd=workspace, identity-first system prompt, `runtime.fast` codex toggle, `team-{name}` session fallback, real `unset` of profile keys in the worker shell.
- State safety (A0): the per-team roster preserve now survives an active-team-key flip between a writer's load and save; session-capture fields are monotonic across stale-snapshot saves.
- Leader terminal protection (B5): a bare `shutdown` spares `team-agent-leader-*` sessions and the tmux server carrying them; the leader pane process tree joins the shutdown protection set.
- Fixed-failure batch (A-1..A-8): `collect` reports the real coordinator status; the takeover reminder honors the arm gate; `watch`/`status` panels read live store data (team filter, latest results, agent detail); a missing leader receiver no longer reads as attached; watcher retries go through the real delivery path; MCP `stuck_cancel`/`send`/`fork` contract fixes; coordinator start refuses incompatible `team.db` schemas.
- Tick & shutdown performance (P1-P7, PERF-6): bounded transcript tail reads (128KB), head-bounded session-capture reads + candidate cap 300, steady-state ticks no longer rewrite `state.json` (tick counter moved to its own metadata file), change-driven compaction events, one pane snapshot per tick, one process-table snapshot + batched TERM/grace/KILL in shutdown (ps forks 10-15 -> 4), orphaned coordinator self-termination, `tick_error` signature dedup.
- Observability (swallow batches 1-4): probe/query/exit/config failures now emit events with non-null errors instead of silent empty results; corrupt provider-config JSON fails explicitly and never rewrites the user's file; MCP scope validation fails closed when the runtime state is unreadable.
- New provider: GitHub Copilot CLI (subscription-tier A-layer: BYOK env, auth hints, per-worker instructions overlay, sqlite session capture).
- Internal: constitution anchors N36-N39 and MUST-17 codified.
