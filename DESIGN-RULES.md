# Team Agent Design Rules

This index records the architecture and governance rules enforced by
[`scripts/gate.sh`](scripts/gate.sh). Run the complete suite from the repository
root:

```bash
scripts/gate.sh
```

The command reports every item as `PASS` or `FAIL`, continues after individual
failures, and exits nonzero if any item fails. Its default Cargo target is
worktree-specific so compiled contracts cannot retain another worktree's
`CARGO_MANIFEST_DIR`; callers may still provide an isolated `CARGO_TARGET_DIR`.

## Module index

| Module or surface | Rule |
| --- | --- |
| `cli/status_port` | [C2: status read-model direction](#c2-status-read-model-direction) |
| `lifecycle/launch` | [C3: launch dependency direction](#c3-launch-dependency-direction) |
| `station` | [C4: station to coordinator ratchet](#c4-station-to-coordinator-ratchet) |
| `cli/lifecycle_port`, `cli/diagnose_port`, `cli/leader_port` | [C5: CLI application-port direction](#c5-cli-application-port-direction) |
| `cli/mod.rs`, `cli/emit.rs` dispatch | [T7: pure CLI root and typed dispatch](#t7-pure-cli-root-and-typed-dispatch) |
| `state` | [State-write authority](#state-write-authority) |
| Runtime `state.json` reads | [Raw-read surface](#raw-read-surface) |
| Split source surfaces | [Composite source guards](#composite-source-guards) |
| platform/process_table, platform/reaper | [T6: single process table and signal executor](#t6-single-process-table-and-signal-executor) |
| Production Rust files | [Line-count ledger](#line-count-ledger) |
| Contract tests | [R6 hermetic static guard](#r6-hermetic-static-guard) |

## C2: status read-model direction

- **Why:** formatting must consume prepared values, not query the message store;
  otherwise data access can move ahead of validation and change error priority.
- **Boundary:** `format.rs` formats caller-provided values. It does not name
  `RuntimeSnapshot` or `latest_result_summaries`, import the snapshot or store,
  or use `super::*`. Conversely, `snapshot.rs` does not reach into `format`.
- **Positive example:** the caller passes prepared values into a formatter.
- **Negative example:** a formatter imports `MessageStore`, or the snapshot
  layer calls `format_agent_status`.
- **Probe:** `scripts/gate.sh` item `reverse-edge-c2-status`.

## C3: launch dependency direction

- **Why:** explicit spec-state imports keep the launch dependency direction visible.
- **Boundary:** `state_projection.rs` imports `has_positive_caller_leader_env`
  and `spec_agent_values` by name from `spec_state` exactly once. `spec_state.rs`
  never imports `state_projection` or `super::*`. The launch facade does not
  wildcard re-export either module.
- **Positive example:** a projection reads a spec through the named helpers.
- **Negative example:** `launch.rs` re-exports `state_projection::*`.
- **Probe:** `scripts/gate.sh` item `reverse-edge-c3-launch`.

## C4: station to coordinator ratchet

- **Why:** the station is the delivery core; each direct reach into the
  legacy coordinator couples sends to a retiring daemon and its process probes.
- **Boundary:** non-comment `crate::coordinator` or `super::super::coordinator` lines under `station/`
  may not exceed the ratchet floor (currently 1: the legacy-coordinator
  retirement call in `station/send.rs`). The floor only moves down.
- **Positive example:** the station retires legacy coordinators through the
  single existing call, once per admitted workspace.
- **Negative example:** a new `crate::coordinator::` call or import anywhere
  under `station/`.
- **Probe:** `scripts/gate.sh` item `reverse-edge-c4-station`.

## C5: CLI application-port direction

- **Why:** the lifecycle, diagnose and leader ports execute state-changing work;
  when they import the handler/presentation layer (`adapters`, `emit`) or hide
  their imports behind `use super::*`, receipt rendering and execution re-tangle
  and a second render can trigger a second effect.
- **Boundary:** `emit.rs (run) -> adapters.rs (cmd_*) -> {lifecycle_port, diagnose_port,
  leader_port} -> lifecycle/ leader/ diagnose/ contract_runtime/ state/`; shared CLI
  text helpers live in the leaf `cli/guidance.rs`. Port files import explicitly.
- **Positive example:** `cli/lifecycle_port/errors.rs` imports `crate::cli::guidance::shell_quote` explicitly and returns receipt `Value`s to `adapters::cmd_*`.
- **Negative example:** `use super::*;` in a port file, or a port calling
  `adapters::append_send_guidance`.
- **Probe:** `scripts/gate.sh` item `reverse-edge-c5-cli-ports`.

## T7: pure CLI root and typed dispatch

- **Why:** a 6,000-line `cli/mod.rs` with a crate-wide `allow(dead_code)` hid an
  unreachable legacy default doctor (about 1,500 lines) and string-matched dispatch
  arms that no verb could reach.
- **Boundary:** `cli/mod.rs` declares modules, re-exports and constants only (no fn,
  no inline `mod … {}`); no `allow(dead_code|unused_imports|unused_variables)` in
  production `src/cli/`; `dispatch_prepared` / `dispatch_machine` match
  `PreparedCommand` exhaustively, derived from the catalog `DispatchKind`, with no `_` arm.
- **Positive example:** adding a catalog verb without a prepared handler fails to compile.
- **Negative example:** a new `fn` in `cli/mod.rs`, or `_ => emit_unknown_subcommand_usage`
  in `dispatch_prepared`.
- **Probe:** `scripts/gate.sh` item `t7-cli-split`.

## State-write authority

- **Why:** direct runtime-state saves outside the repository authority create
  competing write semantics and bypass typed reapply routing.
- **Boundary:** compare the save-call allowlist with the frozen 26-row snapshot
  as a multiset. No row may be restored, duplicated, or renamed relative to
  that snapshot, and the baseline may not rise. The direct save family may
  not be aliased or imported outside `state/persist.rs`,
  `state/projection.rs`, and `state/repository.rs`.
- **Positive example:** a state transition routes through `StateRepository`, and
  removing an obsolete allowlist row lowers the baseline in the same change.
- **Negative example:** raising the baseline, resurrecting a deleted row, or
  importing `save_runtime_state as renamed_save` elsewhere.
- **Probe:** `scripts/gate.sh` item `state-write-ratchet`, which invokes the
  verifier-frozen HARD1 ratchet and HARD2 alias/import contracts.

## Raw-read surface

- **Why:** unclassified reads of canonical `state.json` bypass repository
  migration and routing semantics.
- **Boundary:** the single optional, non-migrating ingress remains
  `StateRepository::load_workspace_if_exists_without_migrations`.
- **Positive example:** an optional diagnostic read calls the named repository
  facade.
- **Negative example:** a second facade reads raw state without migration.
- **Probe:** `scripts/gate.sh` item `raw-read-scanner` runs
  `raw_read_facade_is_the_single_non_migrating_read_ingress`. The HARD3
  enumeration case is ignored and is not run by the gate while ignored.

## Composite source guards

- **Why:** source guards must keep seeing their intended semantic surface after
  a large file is mechanically split; moving a marker into a sibling module
  must not evade a contract.
- **Boundary:** signed send, status, and launch contracts read the facade plus
  its sibling module directory in deterministic relative-path order.
- **Positive example:** the E7 send guard finds registry markers in
  `cli/send/resolve.rs` even though they no longer live in `send.rs`.
- **Negative example:** a guard reads only `send.rs`, so deleting a required
  marker from all sibling modules still passes.
- **Probe:** `scripts/gate.sh` item `composite-source-guards`, which runs the
  existing E7, compact-status, and current-alias contracts without copying
  their assertions into the script.

## T6: single process table and signal executor

- **Why:** five whole-table `ps` samplers, four tree walkers and three TERM/KILL
  loops diverged in coverage, budgets and identity checks; a bare-PID kill entry
  could signal whatever process reused a recorded PID.
- **Boundary:** whole-table `ps` queries only in `platform/process_table.rs`
  (doctor_probe deferred to T8); `platform::process::terminate_pid` called only by
  `platform::reaper::terminate_pinned` (plus the `#[cfg(windows)]` shim stop);
  `reap_child_if_possible` only in `platform/reaper.rs` and `lifecycle/reaper/`;
  no `terminate_pid_tree`; `lifecycle/reaper` and `platform/{reaper,process_table,argv}`
  never name `crate::cli` or `crate::coordinator`; no unbounded `ps` under `platform/`.
- **Positive example:** doctor orphan cleanup pins `(pid, birth)` from one
  `TableQuery::Parents` snapshot, re-proves the root argv, audits via
  `kill_audit::pre_signal_audit`, then calls `terminate_pinned`.
- **Negative example:** a new `Command::new("ps").args(["-axo", …])` in a feature
  module, or a direct `terminate_pid(pid, TerminateForce)` on a PID read from disk.
- **Probe:** `scripts/gate.sh` item `t6-process-probe-reaper`.

## Line-count ledger

- **Why:** the repository still has historical large-file debt, so the honest
  gate is monotonic: debt cannot grow while already-split modules stay small.
- **Boundary:** at most 118 production Rust files may exceed 500 lines. The
  baseline only moves down, and `temporary_debt` must stay empty. The split
  surfaces (`cli/send.rs`, `cli/status_port.rs`, `lifecycle/launch.rs` and
  the Rust files directly inside their sibling module directories) also have
  a per-file limit of 500 lines. Twelve legacy files are exempt only from
  the per-file limit; they still count toward the baseline: `lifecycle/launch.rs`,
  `cli/status_port/brief.rs`, and these ten files under `lifecycle/launch/`:
  `add_agent.rs`, `add_agent_state.rs`, `identity.rs`, `leader_context.rs`,
  `pi_mcp.rs`, `quick_start.rs`, `readiness.rs`, `spec_state.rs`,
  `state_projection.rs`, and `worker_env.rs`.
- **Positive example:** splitting an over-limit file lowers the baseline by one.
- **Negative example:** adding a new 501-line production file, or growing a
  split target back above 500 lines.
- **Probe:** `scripts/gate.sh` item `line-count-ledger`, backed by
  `tools/check_line_count_gate.py` plus the frozen monotonic ceiling.

## R6 hermetic static guard

- **Why:** a contract that touches processes, tmux, sockets, or environment
  state without an isolation boundary can pass locally while damaging a live
  team runtime.
- **Boundary:** dangerous test behavior must declare the established hermetic
  boundary before a contract is accepted.
- **Positive example:** a process-spawning contract uses the repository's
  hermetic test fixture/marker.
- **Negative example:** a test directly launches tmux or a coordinator without
  the hermetic boundary.
- **Probe:** `scripts/gate.sh` item `r6-hermetic-static-guard`, which invokes
  the library case `lifecycle::tests::test_isolation_escape_contract::r6_static_guard_rejects_dangerous_tests_without_hermetic_boundary` exactly.
