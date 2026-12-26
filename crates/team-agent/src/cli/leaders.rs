//! `team-agent leaders` host-level discovery and registry maintenance.
//!
//! Listing is read-only: it validates the derived registry index without
//! deleting entries. Explicit `--prune` is the only path that removes entries.
//! The command is a discovery surface, not a route authority; send callers
//! continue to re-validate through the named-address resolver.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde_json::{json, Value};

use super::{
    types::{LeadersArgs, LeadersView},
    CliError, CmdResult, ExitCode,
};
use crate::leader::addressing::{self, quote as quote_cli_arg};
use crate::leader::registry::{LeaderRegistryEntry, RegistryPruneItem, RegistryPruneReport};

const LIVE_LIMIT: usize = 8;
const LEADERS_HEADER: &str = "status\tterminal\taddress\n";

#[derive(Debug, Clone)]
struct LeaderRow {
    entry: LeaderRegistryEntry,
    status: &'static str,
    stale_reason: Option<String>,
    send_hint: String,
}

/// E7 CLI entry point.
///
/// The default view contains only canonical-live entries. `--all` preserves
/// live and retained stale entries, while `--stale` selects only stale rows.
/// None of the listing views mutates the host registry.
pub fn cmd_leaders(args: &LeadersArgs) -> Result<CmdResult, CliError> {
    let dir = crate::leader::registry::registry_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~/.team-agent/leaders".to_string());
    if args.prune {
        return cmd_prune(args, &dir);
    }

    let grouped = args.view == LeadersView::Live && !args.json;
    let listing = crate::leader::registry::list(args.workspace.as_deref(), grouped);
    let mut unreadable = listing.unreadable;
    if let Some(query) = args.query.as_ref() {
        let query = query.to_lowercase();
        unreadable.retain(|file| file.to_string_lossy().to_lowercase().contains(&query));
    }
    let rows = listing.entries
        .into_iter()
        .map(|(entry, status, reason)| {
            // Short-name conflicts are address diagnostics, not receiver liveness.
            let stale_reason = reason;
            let send_hint = if status == "STALE" {
                "-".to_string()
            } else {
                send_hint(&entry)
            };
            LeaderRow {
                entry,
                status,
                stale_reason,
                send_hint,
            }
        })
        .collect::<Vec<_>>();
    let rows = filter_rows(rows, LeadersView::All, args.query.as_deref());
    let hidden = rows.iter().filter(|r| r.status == "STALE").count() + unreadable.len();
    let mut rows = filter_rows(rows, args.view, None);
    let mut hidden_temporary = 0;
    if args.view == LeadersView::Live {
        unreadable.clear();
        if args.workspace.is_none() {
            let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
            let temp = canonical(&std::env::temp_dir());
            let before = rows.len();
            rows.retain(|row| !canonical(&row.entry.workspace).starts_with(&temp));
            hidden_temporary = before - rows.len();
        }
    }
    rows.sort_by_cached_key(|row| {
        (
            terminal(&row.entry.channel),
            row.entry.workspace.clone(),
            row.entry.team_key.clone(),
        )
    });

    let mut total = rows.len();
    let mut live_text = String::new();
    if grouped {
        total = 0;
        let mut visible = BTreeMap::<_, HashSet<_>>::new();
        for row in &rows {
            visible.entry(&row.entry.workspace).or_default().insert(row.entry.team_key.as_str());
        }
        for (workspace, keys) in visible {
            let leaders = &listing.leaders[workspace];
            let lines = addressing::lines(workspace, leaders, Some(&keys));
            let remaining = LIVE_LIMIT.saturating_sub(total);
            total += lines.len();
            if remaining == 0 || lines.is_empty() {
                continue;
            }
            if leaders.len() == 1 {
                live_text.push_str(&format!("{}\n", workspace.display()));
            } else {
                live_text.push_str(&format!("{} ({} live leaders)\n", workspace.display(), leaders.len()));
                for line in lines.iter().take(remaining) {
                    live_text.push_str(line);
                    live_text.push('\n');
                }
            }
        }
    } else if args.view == LeadersView::Live {
        rows.truncate(LIVE_LIMIT);
    }
    let hint = (args.view == LeadersView::Live && total > LIVE_LIMIT).then(|| format!(
        "showing {LIVE_LIMIT} of {total} live leaders; use --search TEXT to narrow or --all to list every registration"
    ));
    let ambiguous_names: std::collections::BTreeSet<_> = rows.iter()
        .filter(|r| !grouped && r.status == "LIVE" && listing.names[&r.entry.delivery_name] > 1)
        .map(|r| &r.entry.delivery_name).collect();
    if !args.json {
        let mut text = if grouped && !rows.is_empty() {
            live_text
        } else {
            format_leaders_human(&rows, args.view)
        };
        if !unreadable.is_empty() {
            if rows.is_empty() {
                text = LEADERS_HEADER.to_string();
            }
            let mut missing = String::new();
            for file in &unreadable {
                missing.push_str(&format!(
                    "STALE\t-\t{} (registry_entry_unreadable)\n",
                    file.display()
                ));
            }
            text.insert_str(LEADERS_HEADER.len(), &missing);
        }
        for name in &ambiguous_names {
            text.push_str(&format!("Ambiguous short name '{name}'; use the full address.\n"));
        }
        if args.view == LeadersView::Live && hidden > 0 {
            text.push_str(&format!("hidden {hidden} stale entries; use --stale to view or --prune to clean\n"));
        }
        if hidden_temporary > 0 {
            text.push_str(&format!(
                "hidden {hidden_temporary} temporary-workspace entries; use --all to view\n"
            ));
        }
        if let Some(hint) = hint {
            text.push_str(&hint);
            text.push('\n');
        }
        if grouped && text.ends_with('\n') {
            text.pop(); // The command emitter terminates the last line.
        }
        return Ok(CmdResult::human(text));
    }
    let mut result = json!({
        "schema": "team-agent.leaders.v2", "ok": true, "registry_dir": dir,
        "leaders": unreadable.iter().map(|file| json!({
            "file": file.to_string_lossy(), "workspace": Value::Null, "team_key": Value::Null,
            "pane_id": Value::Null, "provider": Value::Null, "leader_session_uuid": Value::Null,
            "provider_attribution": Value::Null, "pane_current_command": Value::Null,
            "tmux_endpoint": Value::Null, "status": "STALE", "send_hint": "-", "stale_reason": "registry_entry_unreadable"
        })).chain(rows.iter().map(|row| {
            let mut value = row_json(row);
            if let Some(parent) = listing.parents.get(&row.entry.workspace)
                .and_then(|parents| parents.get(&row.entry.team_key)) {
                value["parent_team_key"] = json!(parent);
            }
            value
        })).collect::<Vec<_>>(),
        "ambiguous_names": ambiguous_names,
    });
    if let Some(hint) = hint {
        result["total"] = json!(total);
        result["hint"] = json!(hint);
    }
    Ok(CmdResult::from_json(result, true))
}

fn terminal(receiver: &Value) -> String {
    let text = |key: &str| {
        receiver
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let socket = text("tmux_socket")
        .or_else(|| text("tmux_endpoint"))
        .and_then(|s| Path::new(s).file_name());
    match (socket, text("pane_id")) {
        (Some(socket), Some(pane)) => format!("{}:{pane}", socket.to_string_lossy()),
        _ => "-".to_string(),
    }
}

fn address(entry: &LeaderRegistryEntry) -> String {
    format!("{}::{}/leader", entry.workspace.display(), entry.team_key)
}

fn send_hint(entry: &LeaderRegistryEntry) -> String {
    let to = address(entry);
    format!(
        "team-agent send {} {}",
        quote_cli_arg(&to),
        quote_cli_arg("message")
    )
}

fn row_json(row: &LeaderRow) -> Value {
    let receiver = &row.entry.channel;
    let mut value = json!({
        "pane_id": receiver.get("pane_id"), "provider": receiver.get("provider"),
        "provider_attribution": receiver.get("provider_attribution"),
        "pane_current_command": receiver.get("pane_current_command"),
        "leader_session_uuid": receiver.get("leader_session_uuid"),
        "tmux_endpoint": receiver.get("tmux_socket").or_else(|| receiver.get("tmux_endpoint")),
        "workspace": row.entry.workspace, "team_key": row.entry.team_key,
        "status": row.status, "send_hint": row.send_hint,
    });
    #[cfg(unix)]
    if row.status == "LIVE" && crate::pi_rpc::selected(receiver) {
        value["pi_rpc"] = receiver["pi_rpc"].clone();
        if receiver.get("nested_worker").is_none() {
            value["attach_command"] = json!(crate::pi_rpc::attach_command(
                &row.entry.workspace,
                &row.entry.team_key,
                "leader",
            ));
        }
    }
    if let Some(reason) = &row.stale_reason {
        value["stale_reason"] = json!(reason);
    }
    value
}

fn filter_rows(rows: Vec<LeaderRow>, view: LeadersView, query: Option<&str>) -> Vec<LeaderRow> {
    let query = query.map(str::to_lowercase);
    rows.into_iter()
        .filter(|row| match view {
            LeadersView::Live => row.status == "LIVE" || row.status == "AMBIGUOUS",
            LeadersView::All => true,
            LeadersView::Stale => row.status == "STALE",
        })
        .filter(|row| {
            let Some(query) = query.as_deref() else {
                return true;
            };
            [
                row.entry.workspace.display().to_string(),
                row.entry.team_key.clone(),
                row.entry.qualified_name.clone(),
                row.entry.delivery_name.clone(),
            ]
            .iter()
            .any(|field| field.to_lowercase().contains(query))
        })
        .collect()
}

fn format_leaders_human(rows: &[LeaderRow], view: LeadersView) -> String {
    if rows.is_empty() {
        return match view {
            LeadersView::Live => {
                "No live leaders. Run team-agent doctor --workspace . for the current team, or team-agent claim-leader from the leader's tmux pane.\n".to_string()
            }
            LeadersView::All => "No registered leaders. Open a leader with team-agent pi, or run team-agent claim-leader from an agent CLI's tmux pane.\n".to_string(),
            LeadersView::Stale => "No stale leader registrations.\n".to_string(),
        };
    }
    let mut out = String::from(LEADERS_HEADER);
    for row in rows {
        out.push_str(&format!(
            "{}\t{}\t{}\n",
            row.status,
            terminal(&row.entry.channel),
            address(&row.entry)
        ));
    }
    out
}

fn prune_item_json(item: &RegistryPruneItem) -> Value {
    if let Some(file) = &item.file {
        return json!({"file":file.to_string_lossy(), "reason":item.reason});
    }
    json!({
        "workspace": item.workspace.display().to_string(),
        "team_key": item.team_key,
        "reason": item.reason,
    })
}

fn prune_json(report: &RegistryPruneReport) -> Value {
    json!({
        "dry_run": report.dry_run,
        "candidates": report.candidates.iter().map(prune_item_json).collect::<Vec<_>>(),
        "removed": report.removed.iter().map(prune_item_json).collect::<Vec<_>>(),
        "kept": report.kept.iter().map(prune_item_json).collect::<Vec<_>>(),
        "skipped": report.skipped.iter().map(prune_item_json).collect::<Vec<_>>(),
        "errors": report.errors.iter().map(prune_item_json).collect::<Vec<_>>(),
    })
}

fn format_prune_human(report: &RegistryPruneReport) -> String {
    let mut out = format!("dry_run: {}\n", report.dry_run);
    for (label, items) in [
        ("candidates", &report.candidates),
        ("removed", &report.removed),
        ("kept", &report.kept),
        ("skipped", &report.skipped),
        ("errors", &report.errors),
    ] {
        out.push_str(&format!("{label}: {}\n", items.len()));
        for item in items {
            out.push_str("  ");
            if let Some(file) = &item.file {
                out.push_str(&file.display().to_string());
            } else {
                out.push_str(&item.workspace.display().to_string());
                out.push_str(", team: ");
                out.push_str(&item.team_key);
            }
            out.push_str(" [");
            out.push_str(match item.reason.as_str() {
                "LIVE" => "still live; registration retained",
                "team_key_not_found" => "team no longer exists in the workspace",
                "team_not_alive" => "team is stopped",
                "registry_entry_unreadable" => "registration file cannot be read as a leader entry",
                "registry_entry_missing" => "registration no longer exists",
                "registry_entry_changed" | "canonical_state_changed" => {
                    "registration or team changed; cleanup refused"
                }
                "canonical_state_unavailable" => "team state unavailable; registration retained",
                "registry_lock_unavailable" => "registry lock unavailable; cleanup refused",
                "remove_failed" => "registration removal failed; inspect file permissions",
                _ => "registration could not be verified safely; diagnose the selected workspace",
            });
            out.push_str("]\n");
        }
    }
    out
}

fn cmd_prune(args: &LeadersArgs, dir: &str) -> Result<CmdResult, CliError> {
    let report = crate::leader::registry::prune_registry(args.dry_run, args.workspace.as_deref());
    let value = json!({
        "ok": report.errors.is_empty(),
        "registry_dir": dir,
        "prune": prune_json(&report),
    });
    if args.json {
        return Ok(CmdResult::from_json(value, true));
    }
    let mut result = CmdResult::human(format_prune_human(&report));
    if !report.errors.is_empty() {
        result.exit = ExitCode::Error;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(workspace: &str, team: &str, status: &'static str, send_hint: &str) -> LeaderRow {
        LeaderRow {
            entry: LeaderRegistryEntry {
                schema_version: crate::leader::registry::REGISTRY_SCHEMA_VERSION,
                delivery_name: team.to_string(),
                qualified_name: format!("workspace/{team}"),
                stable_qualified_name: format!("hash/{team}"),
                aliases: Vec::new(),
                workspace: workspace.into(),
                workspace_hash: "hash".to_string(),
                workspace_short: "workspace".to_string(),
                team_key: team.to_string(),
                transport_kind: "direct_tmux".to_string(),
                channel: Value::Null,
                owner_epoch: 1,
                attached_at: String::new(),
                updated_at: String::new(),
                source: "test".to_string(),
                status: "attached".to_string(),
            },
            status,
            stale_reason: (status == "STALE").then(|| "leader_pane_dead".to_string()),
            send_hint: send_hint.to_string(),
        }
    }

    #[test]
    fn leaders_human_is_a_status_table_and_stale_has_no_send() {
        let rows = vec![
            row(
                "/private/tmp/Projects/讨论team-agent",
                "wiki-team",
                "LIVE",
                "send-live",
            ),
            row("/Users/runner/stale", "old-team", "STALE", "-"),
        ];
        let out = format_leaders_human(&rows, LeadersView::All);
        let lines: Vec<_> = out.lines().collect();
        assert_eq!(lines.len(), 3, "one header and both selected rows: {out}");
        assert_eq!(lines[0], "status\tterminal\taddress");
        assert_eq!(lines[1], "LIVE\t-\t/private/tmp/Projects/讨论team-agent::wiki-team/leader");
        assert_eq!(lines[2], "STALE\t-\t/Users/runner/stale::old-team/leader");
    }

    #[test]
    fn stale_rows_are_filtered_from_live_view() {
        let rows = vec![
            row("/live", "live", "LIVE", "send"),
            row("/stale", "stale", "STALE", "-"),
        ];
        let rows = filter_rows(rows, LeadersView::Live, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].entry.team_key, "live");
    }

    #[test]
    fn quote_cli_arg_escapes_single_quotes_without_shell_expansion() {
        assert_eq!(quote_cli_arg("a'b $HOME `date`"), "'a'\\''b $HOME `date`'");
    }

    #[test]
    fn search_matches_selected_fields_case_insensitively() {
        let rows = vec![
            row(
                "/private/tmp/Projects/讨论team-agent",
                "Wiki-Team",
                "LIVE",
                "send",
            ),
            row("/Users/runner/stale", "old-team", "STALE", "-"),
        ];
        let rows = filter_rows(rows, LeadersView::All, Some("WIKI-"));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].entry.team_key, "Wiki-Team");
    }

    // leaders L2 (HF-1, #571): both empty views name claim-leader, verbatim.
    #[test]
    fn empty_view_names_are_explicit() {
        for (view, expected) in [
            (LeadersView::Live, "No live leaders. Run team-agent doctor --workspace . for the current team, or team-agent claim-leader from the leader's tmux pane.\n"),
            (LeadersView::Stale, "No stale leader registrations.\n"),
            (LeadersView::All, "No registered leaders. Open a leader with team-agent pi, or run team-agent claim-leader from an agent CLI's tmux pane.\n"),
        ] {
            assert_eq!(format_leaders_human(&[], view), expected, "leaders L2 (#571): empty {view:?} view text");
        }
    }
}
