//! `team-agent leaders` host-level discovery and registry maintenance.
//!
//! Listing is read-only: it validates the derived registry index without
//! deleting entries. Explicit `--prune` is the only path that removes entries.
//! The command is a discovery surface, not a route authority; send callers
//! continue to re-validate through the named-address resolver.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use serde_json::{json, Value};

use super::{
    output_limit::{Counts, Rendered},
    types::{LeadersArgs, LeadersView},
    CliError, CmdResult, ExitCode,
};
use crate::leader::addressing::{self, quote as quote_cli_arg};
use crate::leader::registry::{LeaderRegistryEntry, RegistryPruneItem, RegistryPruneReport};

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
    Ok(render(args).result)
}

pub(super) fn render(args: &LeadersArgs) -> Rendered {
    let dir = crate::leader::registry::registry_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~/.team-agent/leaders".to_string());
    if args.prune {
        return cmd_prune(args, &dir);
    }

    let listing = crate::leader::registry::list(args.workspace.as_deref(), args.view != LeadersView::Stale);
    let mut unreadable = listing.unreadable;
    if let Some(query) = args.query.as_ref() {
        let query = query.to_lowercase();
        unreadable.retain(|file| file.to_string_lossy().to_lowercase().contains(&query));
    }

    // A matched registration selects its whole conversation. Short names of
    // the other registrations still contribute to ambiguity in the visible row.
    let mut groups = HashMap::new();
    for (workspace, leaders) in &listing.leaders {
        for leader in leaders {
            for key in &leader.teams {
                groups.insert((workspace.as_path(), key.as_str()), leader);
            }
        }
    }
    let mut conflicts = Vec::new();
    let rows = listing.entries.into_iter().map(|(entry, status, stale_reason)| {
        if status == "LIVE" && listing.names[&entry.delivery_name] > 1 {
            conflicts.push((entry.workspace.clone(), entry.team_key.clone(), entry.delivery_name.clone()));
        }
        let send_hint = if status == "STALE" { "-".into() } else { send_hint(&entry) };
        LeaderRow { entry, status, stale_reason, send_hint }
    }).collect();
    let rows = filter_rows(rows, LeadersView::All, args.query.as_deref());
    let mut fields = json!({"schema": "team-agent.leaders.v2"});
    let mut footer = String::new();
    if args.view == LeadersView::Live {
        let hidden = rows.iter().filter(|r| r.status == "STALE").count() + unreadable.len();
        if hidden > 0 {
            fields["hidden_stale"] = json!(hidden);
            footer.push_str(&format!("hidden {hidden} stale entries; use --stale to view or --prune to clean\n"));
        }
        unreadable.clear();
    }
    let mut rows = filter_rows(rows, args.view, None);
    if args.view == LeadersView::Live && args.workspace.is_none() {
        let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
        let temp = canonical(&std::env::temp_dir());
        let before = rows.len();
        rows.retain(|row| !canonical(&row.entry.workspace).starts_with(&temp));
        let hidden = before - rows.len();
        if hidden > 0 {
            fields["hidden_temporary"] = json!(hidden);
            footer.push_str(&format!("hidden {hidden} temporary-workspace entries; use --all to view\n"));
        }
    }

    let group = |row: &LeaderRow| {
        (row.status == "LIVE").then(|| groups[&(row.entry.workspace.as_path(), row.entry.team_key.as_str())])
    };
    let mut visible = BTreeMap::<_, HashSet<_>>::new();
    rows.retain_mut(|row| {
        let Some(leader) = group(row) else { return true };
        if !visible.entry(row.entry.workspace.clone()).or_default().insert(leader.team.as_str()) {
            return false;
        }
        row.entry.team_key.clone_from(&leader.team);
        row.entry.channel.clone_from(&leader.receiver);
        row.send_hint = send_hint(&row.entry);
        true
    });
    rows.sort_by_cached_key(|row| (
        terminal(&row.entry.channel), row.entry.workspace.clone(), row.entry.team_key.clone(),
    ));
    let ambiguous_names: BTreeSet<_> = conflicts.into_iter().filter_map(|(workspace, key, name)| {
        let leader = groups.get(&(workspace.as_path(), key.as_str()))?;
        visible.get(&workspace)?.contains(leader.team.as_str()).then_some(name)
    }).collect();

    let result = if args.json {
        let mut value = fields.clone();
        value["ok"] = json!(true);
        value["registry_dir"] = json!(dir);
        value["ambiguous_names"] = json!(ambiguous_names);
        value["leaders"] = Value::Array(unreadable.iter().map(|file| json!({
            "file": file.to_string_lossy(), "workspace": null, "team_key": null,
            "pane_id": null, "provider": null, "leader_session_uuid": null,
            "provider_attribution": null, "pane_current_command": null,
            "tmux_endpoint": null, "status": "STALE", "send_hint": "-", "stale_reason": "registry_entry_unreadable"
        })).chain(rows.iter().map(|row| {
            let mut value = row_json(row);
            let parent = if let Some(leader) = group(row) {
                if leader.teams.len() > 1 {
                    value["team_keys"] = json!(leader.teams);
                }
                leader.recorded_parent.as_ref()
            } else {
                listing.parents.get(&row.entry.workspace).and_then(|parents| parents.get(&row.entry.team_key))
            };
            if let Some(parent) = parent {
                value["parent_team_key"] = json!(parent);
            }
            value
        })).collect());
        CmdResult::from_json(value, true)
    } else {
        let mut text = if !visible.is_empty() && args.view == LeadersView::Live {
            let mut out = String::new();
            for (workspace, keys) in &visible {
                let leaders = &listing.leaders[workspace];
                if leaders.len() == 1 {
                    out.push_str(&format!("{}\n", workspace.display()));
                } else {
                    out.push_str(&format!("{} ({} live leaders)\n", workspace.display(), leaders.len()));
                    for line in addressing::lines(workspace, leaders, Some(keys)) {
                        out.push_str(&line);
                        out.push('\n');
                    }
                }
            }
            out
        } else if !visible.is_empty() {
            format_table(&rows, |row| group(row).map_or(1, |leader| leader.teams.len()))
        } else {
            format_leaders_human(&rows, args.view)
        };
        if !unreadable.is_empty() {
            if rows.is_empty() {
                text = LEADERS_HEADER.to_string();
            }
            let mut missing = String::new();
            for file in &unreadable {
                missing.push_str(&format!("STALE\t-\t{} (registry_entry_unreadable)\n", file.display()));
            }
            text.insert_str(LEADERS_HEADER.len(), &missing);
        }
        if args.view == LeadersView::All {
            for name in &ambiguous_names {
                text.push_str(&format!("Ambiguous short name '{name}'; use the full address.\n"));
            }
        }
        text.push_str(&footer);
        text.pop(); // write_result terminates the last line.
        CmdResult::human(text)
    };
    let full = Rendered::new(result);
    if !full.oversized() {
        return full;
    }
    let mut counts = Counts::default();
    counts.add("LIVE", rows.iter().filter(|r| r.status == "LIVE").map(|_| None));
    counts.add("STALE", rows.iter().filter(|r| r.status == "STALE").map(|r| r.stale_reason.as_deref())
        .chain(unreadable.iter().map(|_| Some("registry_entry_unreadable"))));
    let flag = match args.view {
        LeadersView::Live => "",
        LeadersView::All => " --all",
        LeadersView::Stale => " --stale",
    };
    let action = format!("Narrow with team-agent leaders{flag} --search TEXT, or add --workspace PATH.");
    counts.refuse(args.json, fields, &footer, &action)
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
            let entry = &row.entry;
            entry.workspace.to_string_lossy().to_lowercase().contains(query)
                || [&entry.team_key, &entry.qualified_name, &entry.delivery_name]
                    .iter().any(|field| field.to_lowercase().contains(query))
                || ["pane_id", "provider", "leader_session_uuid"].iter()
                    .filter_map(|key| entry.channel[*key].as_str())
                    .any(|field| field.to_lowercase() == query)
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
    format_table(rows, |_| 1)
}

fn format_table(rows: &[LeaderRow], team_count: impl Fn(&LeaderRow) -> usize) -> String {
    let mut out = String::from(LEADERS_HEADER);
    for row in rows {
        out.push_str(&format!(
            "{}\t{}\t{}",
            row.status,
            terminal(&row.entry.channel),
            address(&row.entry)
        ));
        let n = team_count(row);
        if n > 1 {
            out.push_str(&format!("\t+{} teams", n - 1));
        }
        out.push('\n');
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
    let mut value = json!({"dry_run": report.dry_run});
    for (label, items) in sections(report) {
        value[label] = Value::Array(items.iter().map(prune_item_json).collect());
    }
    value
}

fn sections(report: &RegistryPruneReport) -> [(&'static str, &[RegistryPruneItem]); 5] {
    [
        ("candidates", &report.candidates),
        ("removed", &report.removed),
        ("kept", &report.kept),
        ("skipped", &report.skipped),
        ("errors", &report.errors),
    ]
}

fn format_prune_human(report: &RegistryPruneReport) -> String {
    let mut out = format!("dry_run: {}\n", report.dry_run);
    for (label, items) in sections(report) {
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
                "workspace_removed" => "workspace no longer exists",
                "workspace_no_state" => "workspace state unavailable; registration retained",
                "leader_pane_dead" => "leader pane has exited or disappeared",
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

fn cmd_prune(args: &LeadersArgs, dir: &str) -> Rendered {
    let report = crate::leader::registry::prune_registry(args.dry_run, args.workspace.as_deref());
    let mut result = if args.json {
        CmdResult::from_json(json!({
            "ok": report.errors.is_empty(), "registry_dir": dir, "prune": prune_json(&report),
        }), true)
    } else {
        let mut text = format_prune_human(&report);
        text.pop();
        CmdResult::human(text)
    };
    if !report.errors.is_empty() {
        result.exit = ExitCode::Error;
    }
    let full = Rendered::new(result);
    if !full.oversized() {
        return full;
    }
    let mut counts = Counts::default();
    for (label, items) in sections(&report) {
        counts.add(label, items.iter().map(|item| Some(item.reason.as_str())));
    }
    if !args.dry_run {
        return counts.pruned(args.json, dir, full.result.exit);
    }
    counts.refuse(args.json, json!({"schema": "team-agent.leaders.v2"}), "",
        "Narrow with team-agent leaders --prune --dry-run --workspace PATH, or inspect entries with team-agent leaders --stale --search TEXT.")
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
