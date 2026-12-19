use super::*;

#[test]
fn human_diagnostics_are_bounded_without_truncating_json() -> crate::TestResult {
    let message = format!("{}\u{1b}marker", "界".repeat(180));
    for as_json in [false, true] {
        let result = render(vec![Link::new(1, "FAIL", message.clone())], Path::new("/project"),
            "test", json!({}), (0, 0), None, "no repair", as_json, Instant::now());
        match result.output {
            CmdOutput::Human(text) => {
                assert!(text.lines().all(|line| line.len() <= 160));
                assert!(!text.chars().any(|ch| ch.is_control() && ch != '\n'));
                assert!(text.lines().next().ok_or("first line")?.ends_with("..."));
            }
            CmdOutput::Json(value) => assert_eq!(value["links"][0]["message"], message),
        }
    }
    Ok(())
}

#[test]
fn failed_seat_remediation_never_restarts_healthy_siblings() {
    let action = restart_action(Path::new("/project path"), "X 运维", Some("worker-one"));
    assert_eq!(action.argv, ["team-agent", "restart", "worker-one", "--workspace", "/project path", "--team", "X 运维", "--json"]);
    assert!(!action.display().contains("worker-two"));
}

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> crate::TestResult<Self> {
        let path = std::env::temp_dir().join(format!(
            "doctor-unit-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[test]
fn contract_incarnation_ignores_only_its_legacy_helper_records() -> crate::TestResult {
    let tmp = Scratch::new()?;
    let logs = tmp.0.join(".team/logs");
    fs::create_dir_all(&logs)?;
    let events = ["migrated", "legacy"].map(|agent| json!({"event":"mcp.server_started",
        "owner_team_id":"current", "agent_id":agent, "pid":123, "birth_identity":"stale"}).to_string()).join("\n");
    fs::write(logs.join("events.jsonl"), &events)?;
    let rows = json!({"migrated":{"provider":"cursor","runtime_family":"contract","status":"running"},
        "legacy":{"provider":"pi","status":"running"}});
    let records = helpers(&tmp.0, "current", rows.as_object().ok_or("object field")?);
    assert!(!records.contains_key("migrated"));
    assert_eq!(records["legacy"], (123, "stale".into()));
    assert_eq!(fs::read_to_string(logs.join("events.jsonl"))?, events);
    Ok(())
}

#[cfg(unix)]
#[test]
fn host_requires_current_image_evidence_even_for_pi() -> crate::TestResult {
    use crate::lifecycle::launch::{resolve_mcp_config, write_worker_mcp_config_for_provider};
    use crate::provider::{AuthMode, Provider};

    let tmp = Scratch::new()?;
    let ws = tmp.0.canonicalize()?;
    let config = crate::provider::get_adapter(Provider::Pi).mcp_config(AuthMode::Subscription)?;
    let config = resolve_mcp_config(config, &ws, "worker", "owner");
    let path = write_worker_mcp_config_for_provider(
        &ws, "owner", "worker", &config, Some(Provider::Pi),
    )?;
    let started = chrono::Utc::now();
    let mut state = json!({"agents": {"worker": {
        "provider": "pi", "status": "running", "mcp_config": path,
        "pane_pid": crate::platform::process::current_parent_pid(), "pane_id": "%1",
        "spawned_at": started.to_rfc3339()
    }}});
    let probe = |state: &Value| -> crate::TestResult<_> {
        let agents = state["agents"].as_object().ok_or("missing agents")?;
        Ok(host_images(&ws, "owner", agents, state))
    };
    for provider in ["pi", "copilot"] {
        state["agents"]["worker"]["provider"] = json!(provider);
        let (status, message, _) = probe(&state)?;
        assert_eq!(status, "WARN", "{provider}: {message}");
        assert!(message.contains("worker: helper loaded image unverified"));
    }

    crate::mcp_server::readiness::publish(&ws, "owner", "worker", started)?;
    // The same process and receipt must work independently of startup policy.
    assert_eq!(probe(&state)?.0, "PASS", "eager worker control");
    state["agents"]["worker"]["provider"] = json!("pi");
    let mut stale = state.clone();
    stale["agents"]["worker"]["spawned_at"] =
        json!((started + chrono::Duration::seconds(1)).to_rfc3339());
    assert_eq!(probe(&stale)?.0, "WARN", "previous incarnation");
    let (status, message, _) = probe(&state)?;
    assert_eq!(status, "PASS", "current Pi handshake: {message}");

    state["agents"]["peer"] = json!({"provider": "copilot", "status": "running"});
    let (status, message, _) = probe(&state)?;
    assert_eq!(status, "WARN");
    assert!(message.contains("peer: helper loaded image unverified"));
    assert!(!message.contains("worker:"));

    let receipt = fs::read_dir(ws.join(".team/runtime/mcp-handshakes"))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "json"))
        .ok_or("missing receipt")?;
    let mut evidence: Value = serde_json::from_slice(&fs::read(&receipt)?)?;
    evidence["server"]["identity"]["executable_sha256"] =
        json!(team_agent_contract::host::digest(b"previous build"));
    fs::write(&receipt, serde_json::to_vec(&evidence)?)?;
    // A server that forwards each tool call via PATH runs no business code of its
    // own image, so an older resident image is not skew and asks for no restart.
    state["agents"]
        .as_object_mut()
        .ok_or("agents")?
        .remove("peer");
    let (status, message, seat) = probe(&state)?;
    assert_eq!(
        status, "PASS",
        "forwarding server with an older resident image: {message}"
    );
    assert!(!message.contains("binary_skew"), "{message}");
    assert_eq!(seat, None);

    // A proven image mismatch of a 0.7.4 server (no forwarding mark) takes precedence
    // over an unverified peer.
    let mut legacy = serde_json::Map::new();
    for key in [
        "workspace",
        "owner",
        "agent",
        "started_at",
        "flushed_at",
        "server",
        "ancestors",
    ] {
        legacy.insert(key.into(), evidence[key].clone());
    }
    legacy.insert("schema".into(), json!(1));
    fs::write(receipt, serde_json::to_vec(&Value::Object(legacy))?)?;
    state["agents"]["peer"] = json!({"provider": "copilot", "status": "running"});
    let (status, message, seat) = probe(&state)?;
    assert_eq!(status, "FAIL", "{message}");
    assert!(message.contains("binary_skew: worker"));
    assert_eq!(seat.as_deref(), Some("worker"));
    Ok(())
}

fn args(workspace: PathBuf) -> DoctorArgs {
    DoctorArgs {
        spec: None,
        workspace,
        gate: None,
        comms: false,
        team: None,
        fix: false,
        fix_schema: false,
        cleanup_orphans: false,
        confirm: false,
        json: true,
    }
}
fn output(result: CmdResult) -> crate::TestResult<String> {
    Ok(crate::cli::emit::emit(&result.output, result.as_json).ok_or("rendered doctor output")?)
}

#[test]
fn unscoped_doctor_refuses_multiple_alive_teams_without_following_active_pointer() -> crate::TestResult {
    let scratch = Scratch::new()?;
    let path = scratch.0.join(".team/runtime/state.json");
    fs::create_dir_all(path.parent().ok_or("parent directory")?)?;
    fs::write(&path, serde_json::to_vec(&json!({"active_team_key":"first", "teams":{
        "first":{"status":"alive","agents":{}}, "second":{"status":"alive","agents":{}}
    }}))?)?;
    let before = fs::read(&path)?;
    let text = output(run(&args(scratch.0.clone())))?;
    let value: Value = serde_json::from_str(&text)?;
    assert_eq!(value["ok"], false);
    assert_eq!(value["links"][0]["status"], "FAIL");
    assert!(value["links"][0]["message"].as_str().ok_or("string field")?.contains("ambiguous team selection"));
    assert!(text.contains("select a team explicitly"));
    assert_eq!(fs::read(path)?, before);
    Ok(())
}

#[test]
fn invalid_workspace_refuses_without_creation_guidance_or_filesystem_changes() -> crate::TestResult {
    let scratch = Scratch::new()?;
    let missing = scratch.0.join("nonexistent-workspace");
    let file = scratch.0.join("not-a-directory");
    fs::write(&file, "fixture")?;
    for workspace in [&missing, &file] {
        let result = run(&args(workspace.clone()));
        assert_eq!(result.exit, super::super::ExitCode::Error);
        let text = output(result)?;
        let value: Value = serde_json::from_str(&text)?;
        assert_eq!(value["links"][0]["status"], "FAIL");
        let message = value["links"][0]["message"].as_str().ok_or("string field")?;
        assert!(message.contains("invalid workspace") && message.contains(workspace.to_str().ok_or("UTF-8 path")?), "{text}");
        assert!(!text.contains("create it with") && !text.contains("team-agent start") && !text.contains("team-agent status"), "{text}");
        assert!(value["next_action"]["argv"].as_array().ok_or("array field")?.is_empty());
        assert!(value["next_action"]["context"].as_str().ok_or("string field")?.contains("--workspace"));
    }
    assert!(!missing.exists());
    assert_eq!(fs::read_to_string(&file)?, "fixture");
    assert_eq!(fs::read_dir(&scratch.0)?.count(), 1);
    Ok(())
}

#[test]
fn missing_named_team_advises_creation_without_writing_files() -> crate::TestResult {
    let scratch = Scratch::new()?;
    let mut request = args(scratch.0.clone());
    request.team = Some("release-review".into());
    for json in [true, false] {
        request.json = json;
        let text = output(run(&request))?;
        assert!(text.contains("create it with"), "{text}");
        assert!(text.contains("team-agent start AGENT --team release-review"), "{text}");
        assert_eq!(fs::read_dir(&scratch.0)?.count(), 0);
    }
    Ok(())
}

#[test]
fn scope_encoding_is_injective_and_rejects_traversal() -> crate::TestResult {
    use crate::model::paths::{decode_scope_component, encode_scope_component};
    let names = [
        "X 运维",
        "X_运维",
        "x 运维",
        "X%20运维",
        "远程Agent安卓",
        "é",
        "e\u{301}",
        "space station 🚀",
        "legacy-team_1.v2",
    ];
    let mut paths = std::collections::BTreeSet::new();
    for name in names {
        let encoded = encode_scope_component(name)?;
        assert!(encoded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-%".contains(&b)));
        assert_eq!(decode_scope_component(&encoded)?, name);
        assert!(
            paths.insert(encoded.to_ascii_lowercase()),
            "filesystem alias: {name}"
        );
    }
    assert_eq!(
        encode_scope_component("legacy-team_1.v2")?,
        "legacy-team_1.v2"
    );
    for name in [
        "",
        " ",
        ".",
        "..",
        "../other",
        "/tmp/other",
        "a\\b",
        "a\0b",
        "a\nb",
    ] {
        assert!(encode_scope_component(name).is_err(), "accepted {name:?}");
    }
    for path in ["%", "%2", "%GG", "%2F", "%41", "%FF"] {
        assert!(decode_scope_component(path).is_err());
    }
    Ok(())
}

#[test]
fn utf8_inbox_and_seat_projection_preserve_verbatim_scope() -> crate::TestResult {
    let scratch = Scratch::new()?;
    for team in ["X 运维", "X_运维", "x 运维", "X%20运维"] {
        crate::inbox_store::store(&scratch.0, "leader", &json!({"team":team,"content":team}))?;
        assert_eq!(
            crate::inbox_store::read(&scratch.0, "leader", 5, Some(team))?["messages"][0]
                ["team"],
            team
        );
        let mut state =
            json!({"team_key":team,"agents":{"worker":{"provider":"fake","status":"stopped"}}});
        crate::station::projection::publish(&scratch.0, &mut state, team, &["worker"])?;
        assert_eq!(
            crate::station::projection::target(&scratch.0, team, "worker")?
                .ok_or("missing fixture state")?
                .scope
                .team,
            team
        );
    }
    let view = crate::station::projection::read_workspace(&scratch.0)?
        .ok_or("missing fixture state")?;
    assert_eq!(view["teams"].as_object().ok_or("object field")?.len(), 4);
    for team in ["X 运维", "X_运维", "x 运维", "X%20运维"] {
        assert_eq!(view["teams"][team]["team_key"], team);
    }
    Ok(())
}

#[test]
fn storage_failure_is_not_relabelled_as_missing_leader() -> crate::TestResult {
    let scratch = Scratch::new()?;
    fs::create_dir_all(scratch.0.join(".team/runtime"))?;
    fs::write(scratch.0.join(".team/runtime/state.json"), serde_json::to_vec(&json!({
        "active_team_key":"probe", "teams":{"probe":{"team_key":"probe","agents":{},
        "leader_receiver":{"pane_id":"%99","provider":"fake","tmux_socket":"owned-absent-host"}}}
    }))?)?;
    fs::write(scratch.0.join(".team/inbox"), "not a directory")?;
    let request = crate::cli::SendArgs {
        target: Some("leader".into()),
        message: vec!["must not send".into()],
        targets: None,
        workspace: scratch.0.clone(),
        team: None,
        task: None,
        sender: crate::messaging::TrustedSender::operator(),
        no_ack: false,
        no_wait: true,
        watch_result: false,
        timeout: 0.0,
        confirm_human: false,
        json: true,
        message_id: None,
        presentation: Default::default(),
        pane: None,
        to_name: None,
        to_leader: None,
    };
    let error = crate::cli::cmd_send(&request).err().ok_or("expected an error")?;
    let crate::cli::CliError::Runtime(cause) = error else {
        return Err(format!("storage cause replaced: {error:?}").into())
    };
    assert!(!cause.contains("not present in any team"));
    assert!(
        cause.contains("directory") || cause.contains("os error"),
        "{cause}"
    );
    Ok(())
}

#[test]
fn default_scope_recovers_only_the_unique_team() -> crate::TestResult {
    let scratch = Scratch::new()?;
    fs::create_dir_all(scratch.0.join(".team/runtime"))?;
    let path = scratch.0.join(".team/runtime/state.json");
    let mut state =
        json!({"active_team_key":"current","teams":{"X 运维":{"team_key":"X 运维","agents":{}}}});
    fs::write(&path, serde_json::to_vec(&state)?)?;
    assert_eq!(
        crate::direct_delivery::directory(&scratch.0, None)?
            .team
            .as_deref(),
        Some("X 运维")
    );
    assert!(crate::direct_delivery::directory(&scratch.0, Some("current")).is_err());
    state["teams"]["other"] = json!({"team_key":"other","agents":{}});
    fs::write(&path, serde_json::to_vec(&state)?)?;
    assert!(crate::direct_delivery::directory(&scratch.0, None).is_err());
    state["active_team_key"] = json!("X 运维");
    fs::write(&path, serde_json::to_vec(&state)?)?;
    assert!(crate::direct_delivery::directory(&scratch.0, None).is_err());
    assert_eq!(
        crate::direct_delivery::directory(&scratch.0, Some("X 运维"))?
            .team
            .as_deref(),
        Some("X 运维")
    );
    Ok(())
}

#[test]
fn inbox_probe_distinguishes_checksum_failure_from_uncommitted_tail() -> crate::TestResult {
    let scratch = Scratch::new()?;
    crate::inbox_store::store(
        &scratch.0,
        "leader",
        &json!({"team":"probe","content":"good"}),
    )?;
    let path = scratch.0.join(".team/inbox/probe/leader/00000001.jsonl");
    let original = fs::read_to_string(&path)?;
    assert_eq!(
        crate::inbox_store::probe_tail(&scratch.0, "leader", Some("probe"))?,
        (1, false)
    );
    OpenOptions::new()
        .append(true)
        .open(&path)?
        .write_all(b"{partial")?;
    assert_eq!(
        crate::inbox_store::probe_tail(&scratch.0, "leader", Some("probe"))?,
        (1, true)
    );
    fs::write(&path, original.replace("good", "evil"))?;
    assert!(
        crate::inbox_store::probe_tail(&scratch.0, "leader", Some("probe"))
            .err().ok_or("expected an error")?
            .contains("inbox_frame_invalid")
    );
    Ok(())
}

#[test]
fn storage_probe_cleans_its_artifacts() -> crate::TestResult {
    let scratch = Scratch::new()?;
    let agents = serde_json::Map::new();
    assert!(filesystem_probe(&scratch.0, "probe", &agents)?
        .contains("write/read/rename/delete"));
    assert!(!scratch.0.join(".team/runtime/.doctor").exists());
    Ok(())
}

#[test]
fn storage_probe_preserves_another_invocations_directory() -> crate::TestResult {
    let scratch = Scratch::new()?;
    let foreign = scratch.0.join(".team/runtime/.doctor/another-owner");
    assert!(fs::create_dir_all(&foreign).is_ok());
    assert!(filesystem_probe(&scratch.0, "probe", &serde_json::Map::new()).is_ok());
    assert!(foreign.is_dir());
    Ok(())
}

#[test]
#[cfg(unix)]
fn contended_runtime_lock_is_inconclusive_not_deadlock() -> crate::TestResult {
    let scratch = Scratch::new()?;
    fs::create_dir_all(scratch.0.join(".team/runtime"))?;
    let path = scratch.0.join(".team/runtime/state-save.lock");
    let lock = File::create(&path)?;
    assert!(crate::platform::file_lock::try_lock_once_nonblocking(&lock)?);
    let error = filesystem_probe(&scratch.0, "probe", &serde_json::Map::new()).err().ok_or("expected an error")?;
    assert!(error.starts_with("INCONCLUSIVE:"));
    assert!(path.exists());
    assert!(!scratch.0.join(".team/runtime/.doctor").exists());
    Ok(())
}

#[test]
fn rendering_is_bounded_and_not_a_round_trip_claim() -> crate::TestResult {
    let links: Vec<_> = (1..=6)
        .map(|n| {
            Link::new(
                n,
                "PASS",
                if n == 6 {
                    "leader %0@/owned/leader.sock reachable"
                } else {
                    "checked"
                },
            )
        })
        .collect();
    let human = output(render(
        links.clone(),
        Path::new("/owned/workspace"),
        "probe",
        json!({}),
        (1, 1),
        None,
        "",
        false,
        Instant::now(),
    ))?;
    assert_eq!(human.lines().count(), 1);
    assert!(human.contains("all 6 links passed"));
    assert!(human.contains("%0@/owned/leader.sock") && human.ends_with("s]"));
    let machine = output(render(
        links,
        Path::new("/owned/workspace"),
        "probe",
        json!({}),
        (1, 1),
        None,
        "",
        true,
        Instant::now(),
    ))?;
    assert!(machine.len() < 2000);
    let value: Value = serde_json::from_str(&machine)?;
    assert_eq!(value["links"][5]["link"], "return");
    assert_eq!(value["links"][5]["proof"], "probed");
    assert_eq!(value["links"][3]["proof"], "exercised");
    assert!(value["links"]
        .as_array()
        .ok_or("array field")?
        .iter()
        .all(|link| matches!(link["proof"].as_str(), Some("probed" | "exercised"))));
    assert!(value["links"][5]["message"]
        .as_str()
        .ok_or("string field")?
        .contains("%0@/owned/leader.sock"));
    assert_eq!(
        serde_json::from_str::<Value>(&machine)?["links"]
            .as_array()
            .ok_or("array field")?
            .len(),
        6
    );
    for banned in ["coordinator", "providers", "details:"] {
        assert!(!machine.contains(banned));
    }
    Ok(())
}

#[test]
fn caller_scope_does_not_depend_on_workers_or_receiver_metadata() {
    let caller = json!({"socket":"/owned/live.sock","pane":"%0","session":"live-session"});
    let mut raw = json!({"teams":{
        "dead":{"tmux_socket":"/owned/dead.sock","session_name":"dead","agents":{}},
        "live":{"tmux_socket":"/owned/live.sock","session_name":"live-session","agents":{}}
    }});
    assert_eq!(caller_team(&raw, &caller).as_deref(), Some("live"));
    raw["teams"]["live"]["agents"]["worker"] =
        json!({"status":"running","pane_id":"%0","native_endpoint":"/owned/live.sock"});
    assert_eq!(
        caller_team(&raw, &caller),
        None,
        "an active worker is not a leader context"
    );
    raw["teams"]["live"]["agents"]["worker"]["native_endpoint"] = json!("/owned/dead.sock");
    assert_eq!(
        caller_team(&raw, &caller).as_deref(),
        Some("live"),
        "pane IDs are socket-qualified"
    );
    raw["teams"]["other"] = raw["teams"]["live"].clone();
    assert_eq!(
        caller_team(&raw, &caller),
        None,
        "ambiguous caller anchors must not pick an arbitrary team"
    );
}

#[test]
fn claim_remedy_preserves_argv_and_execution_context_without_force() -> crate::TestResult {
    let remedy = action("claim-leader", Path::new("/owned/X 运维"), "X 运维");
    let value = serde_json::to_value(&remedy)?;
    assert_eq!(
        value["argv"],
        json!([
            "team-agent",
            "claim-leader",
            "--workspace",
            "/owned/X 运维",
            "--team",
            "X 运维",
            "--confirm",
            "--json"
        ])
    );
    assert_eq!(value["context"], "from the current leader terminal");
    assert!(remedy.display().contains("--workspace '/owned/X 运维'"));
    assert!(!remedy.argv.iter().any(|arg| arg == "--force"));
    Ok(())
}

#[test]
fn claim_fix_is_copyable_and_context_is_separate() -> crate::TestResult {
    let links = (1..=6)
        .map(|n| Link::new(n, if n == 6 { "FAIL" } else { "PASS" }, "checked"))
        .collect();
    let remedy = action("claim-leader", Path::new("/owned/X 运维"), "X 运维");
    let expected = format!("fix: {}", remedy.display());
    let human = output(render(
        links,
        Path::new("/owned/X 运维"),
        "X 运维",
        json!({}),
        (1, 1),
        Some(remedy),
        "no forced takeover",
        false,
        Instant::now(),
    ))?;
    assert!(human.lines().count() <= 10);
    assert!(human.lines().any(|line| line == expected));
    assert!(human
        .lines()
        .any(|line| line == "context: from the current leader terminal"));
    assert!(expected.starts_with("fix: team-agent claim-leader "));
    assert!(!expected.contains("from the current leader terminal"));
    Ok(())
}

#[test]
fn invalid_scope_blocks_without_creating_workspace() -> crate::TestResult {
    let scratch = Scratch::new()?;
    let missing = scratch.0.join("absent");
    let mut request = args(missing.clone());
    let machine: Value = serde_json::from_str(&output(run(&request))?)?;
    assert_eq!(machine["links"][0]["status"], "FAIL");
    assert!(machine["links"].as_array().ok_or("array field")?[1..]
        .iter()
        .all(|link| link["status"] == "BLOCKED"));
    request.json = false;
    assert!(output(run(&request))?.lines().count() <= 5);
    assert!(!missing.exists());
    Ok(())
}

#[test]
#[cfg(unix)]
fn native_probe_deadline_includes_wrapper_children_and_output_pipes() -> crate::TestResult {
    let start = Instant::now();
    let error = crate::tmux_backend::RealCommandRunner
        .run_with_budget(
            &["sh".into(), "-c".into(), "sleep 4".into()],
            Duration::from_millis(100),
        )
        .err().ok_or("expected an error")?;
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(start.elapsed() < Duration::from_secs(1));

    let scratch = Scratch::new()?;
    let delayed_effect = scratch.0.join("must-not-appear");
    let command = format!(
        "(sleep 0.3; printf done > '{}') & exit 0",
        delayed_effect.display()
    );
    let error = crate::tmux_backend::RealCommandRunner
        .run_with_budget(
            &["sh".into(), "-c".into(), command],
            Duration::from_millis(100),
        )
        .err().ok_or("expected an error")?;
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    std::thread::sleep(Duration::from_millis(350));
    assert!(
        !delayed_effect.exists(),
        "timed-out wrapper descendant survived"
    );
    Ok(())
}
