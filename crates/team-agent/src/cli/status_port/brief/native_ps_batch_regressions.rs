#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;

fn registered(endpoint: &str, pane: &str) -> RegisteredNode {
    RegisteredNode {
        name: format!("{endpoint}-{pane}"),
        provider: "pi".into(),
        model: Some("fixture-model".into()),
        effort: Some("high".into()),
        endpoint: Some(endpoint.into()),
        session: Some("hp".into()),
        window: Some("w".into()),
        pane: Some(pane.into()),
        lifecycle: None,
    }
}

#[test]
fn issue338_unknown_status_has_reason_and_same_scope_next_action() {
    let state = json!({
        "team_key": "scoped-team", "session_name": "sess",
        "agents": {"worker": {"provider": "pi", "status": "running"}}
    });
    let status = status_brief_scoped(Path::new("/owned/workspace with spaces"), &state, None);
    let node = &status["nodes"][0];
    assert_eq!(node["runtime_status"], "unknown");
    assert_eq!(node["observation_reason"], "endpoint_unregistered");
    let action = node["next_action"].as_str().unwrap();
    assert!(action.contains("--workspace '/owned/workspace with spaces'"));
    assert!(action.contains("--team 'scoped-team'"));
    assert!(action.contains("doctor"));
    assert!(!action.contains("restart"));
}

#[test]
fn issue338_confirmed_zombie_is_not_reported_as_unexplained_unknown() {
    let node = registered("e1", "%7");
    let probe = sample_native_panes("hp\tw\t%7\t123\tpi\n", "e1", std::slice::from_ref(&node), |_| {
        BTreeMap::from([(123, ProcessSnapshot { zombie: true })])
    });
    let value = project_node(&node, Some(&Some(probe))).into_json();
    assert_eq!(value["runtime_status"], "unknown");
    assert_eq!(value["observation_reason"], "pane_process_exited");
    assert!(value["tmux_command"].is_null());
}

#[test]
fn eight_panes_use_one_endpoint_query() {
    let registered = (0..8)
        .map(|i| registered("e1", &format!("%{i}")))
        .collect::<Vec<_>>();
    let panes = (0..8)
        .map(|i| format!("hp\tw\t%{i}\t{}\tpi\n", 100 + i))
        .collect::<String>();
    let rows = (0..8)
        .map(|i| format!("{} 1 S pi\n", 100 + i))
        .collect::<String>();
    let mut calls = Vec::new();
    let result = sample_native_panes(&panes, "e1", &registered, |pids| {
        calls.push(pids.iter().copied().collect::<Vec<_>>());
        parse_process_snapshots(rows.as_bytes(), pids)
    });
    assert_eq!(calls, vec![(100..108).collect::<Vec<_>>()]);
    assert_eq!(result.nodes.len(), 8);
    assert!(result.nodes.iter().all(|node| node.provider == "pi"
        && node.activity == "unknown"
        && node.health == "unknown"));
}

#[test]
fn pid_deduplication_and_command_preserve_the_privacy_whitelist() {
    let mut calls = Vec::new();
    let result = sample_native_panes(
        "hp\tw\t%1\t11\tsh\nhp\tw\t%2\t011\tsh\n",
        "e1",
        &[],
        |pids| {
            calls.push(pids.iter().copied().collect::<Vec<_>>());
            parse_process_snapshots(b"11 1 S sh\n", pids)
        },
    );
    assert_eq!(calls, vec![vec![11]]);
    assert_eq!(result.nodes.len(), 2);
    let pids = BTreeSet::from([22, 11]);
    let command = process_snapshot_command(&pids);
    assert_eq!(command.get_program(), "ps");
    assert_eq!(
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
        vec!["-o", "pid=,ppid=,stat=,comm=", "-p", "11,22"]
    );
    let command = process_snapshot_command(&BTreeSet::from([11]));
    assert_eq!(command.get_args().last().unwrap(), "11");
}

#[cfg(unix)]
#[test]
fn native_ps_partial_selection_preserves_a_live_pid() {
    let pid = std::process::id();
    // Darwin ps rejects i32::MAX as invalid syntax; use a real exited PID.
    let mut exited = Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().unwrap();
    let dead_pid = exited.id();
    assert!(exited.wait().unwrap().success());
    let requested = BTreeSet::from([pid, dead_pid]);
    let command = process_snapshot_command(&requested);
    // Absolute ps avoids unrelated PATH-fixture mutation in parallel unit tests.
    let output = Command::new("/bin/ps")
        .args(command.get_args())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "partial PID selection must not poison the live row"
    );
    let snapshots = parse_process_snapshots(&output.stdout, &requested);
    assert!(!snapshots.get(&pid).unwrap().zombie);
    assert!(!snapshots.contains_key(&(i32::MAX as u32)));
}

#[test]
fn single_pane_has_no_health_or_activity_from_its_command_name() {
    let registered = vec![registered("e1", "%1")];
    let result = sample_native_panes("hp\tw\t%1\t11\tsh\n", "e1", &registered, |pids| {
        assert_eq!(pids, &BTreeSet::from([11]));
        parse_process_snapshots(b"11 1 S sh\n", pids)
    });
    assert_eq!(result.nodes.len(), 1);
    assert_eq!(result.nodes[0].provider, "pi");
    assert_eq!(result.nodes[0].activity, "unknown");
    assert_eq!(result.nodes[0].health, "unknown");
}

#[test]
fn missing_rows_and_zombies_omit_only_their_panes() {
    let panes = "hp\tw\t%1\t11\tsh\nhp\tw\t%2\t22\tpi\nhp\tw\t%3\t33\tpi\nhp\tw\t%4\t\tsh\n";
    let result = sample_native_panes(panes, "e1", &[], |pids| {
        parse_process_snapshots(b"22 1 Z+ dead\n11 1 S sh\n999 1 S unrelated\n33 1\n", pids)
    });
    assert_eq!(
        result
            .nodes
            .iter()
            .map(|node| node.pane.as_str())
            .collect::<Vec<_>>(),
        vec!["%1", "%4"]
    );
    assert!(result
        .nodes
        .iter()
        .all(|node| node.activity == "unknown" && node.health == "unknown"));
}

#[test]
fn empty_or_invalid_pid_sets_do_not_run_ps() {
    let panes = "hp\tw\t%1\t\tsh\nhp\tw\t%2\t0\tsh\nhp\tw\t%3\t1,2\tsh\nhp\tw\t%4\t4294967295\tsh\n\tw\t%5\t99\tsh\n";
    let result = sample_native_panes(panes, "e1", &[], |_| {
        panic!("no valid PID means no ps query")
    });
    assert_eq!(result.nodes.len(), 1);
    assert_eq!(result.nodes[0].pane, "%1");
    assert_eq!(result.nodes[0].health, "unknown");
}

#[test]
fn snapshot_failure_and_endpoint_results_are_not_shared() {
    let registered = vec![registered("e1", "%1"), registered("e2", "%1")];
    let mut calls = Vec::new();
    let first = sample_native_panes("hp\tw\t%1\t88\tsh\n", "e1", &registered, |pids| {
        calls.push(("e1", pids.iter().copied().collect::<Vec<_>>()));
        BTreeMap::new()
    });
    let second = sample_native_panes("hp\tw\t%1\t88\tsh\n", "e2", &registered, |pids| {
        calls.push(("e2", pids.iter().copied().collect::<Vec<_>>()));
        parse_process_snapshots(b"88 1 S sh\n", pids)
    });
    assert_eq!(calls, vec![("e1", vec![88]), ("e2", vec![88])]);
    assert!(first.nodes.is_empty());
    assert_eq!(second.nodes.len(), 1);
    let failed = Some(first);
    assert_eq!(
        project_node_with_attach(&registered[0], Some(&failed))
            .0
            .health,
        "unknown"
    );
    let live = Some(second);
    let node = project_node_with_attach(&registered[1], Some(&live)).0;
    assert_eq!((node.runtime_status.as_str(), node.health.as_str()), ("running", "unknown"));
}

#[test]
fn duplicate_process_rows_cannot_hide_a_zombie() {
    let requested = BTreeSet::from([11]);
    for rows in [
        b"11 1 Z dead\n11 1 S sh\n".as_slice(),
        b"11 1 S sh\n11 1 Z dead\n".as_slice(),
    ] {
        assert!(
            parse_process_snapshots(rows, &requested)
                .get(&11)
                .unwrap()
                .zombie
        );
    }
    assert!(parse_process_snapshots(b"not a process row\n", &requested).is_empty());
}

#[test]
fn json_and_human_keep_nine_fields_without_ps_details() {
    let registered = vec![registered("e1", "%1"), registered("e1", "%2")];
    let probe = Some(sample_native_panes(
        "hp\tw\t%1\t11\tsh\nhp\tw\t%2\t22\tpi\n",
        "e1",
        &registered,
        |pids| {
            parse_process_snapshots(
                b"22 1 R PRIVATE_COMMAND_DETAIL\n11 1 S PRIVATE_COMMAND_DETAIL\n",
                pids,
            )
        },
    ));
    let projected = registered
        .iter()
        .map(|node| project_node_with_attach(node, Some(&probe)))
        .collect::<Vec<_>>();
    let keys = BTreeSet::from([
        "name",
        "provider",
        "model",
        "effort",
        "runtime_status",
        "activity",
        "health",
        "session_name",
        "tmux_command",
        // Without health evidence the running seat also says why.
        "observation_reason",
    ]);
    for (node, _) in &projected {
        let json = node.clone().into_json();
        assert_eq!(
            json.as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            keys
        );
        assert_eq!(json["model"], "fixture-model");
        assert_eq!(json["effort"], "high");
        assert_eq!(json["runtime_status"], "running");
        assert_eq!(json["health"], "unknown");
        assert!(!json.to_string().contains("PRIVATE_COMMAND_DETAIL"));
    }
    let human = format_multi_node_brief(projected);
    let mut lines = human.lines().skip_while(|line| !line.starts_with("NAME\t"));
    assert_eq!(lines.next().unwrap().split('\t').count(), 9);
    assert!(lines.all(|line| line.split('\t').count() == 9));
    assert!(!human.contains("PRIVATE_COMMAND_DETAIL"));
}
