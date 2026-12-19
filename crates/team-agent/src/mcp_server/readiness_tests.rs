#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::model::enums::Provider;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;

struct Case {
    ws: PathBuf,
    state: Value,
    started: DateTime<Utc>,
}

impl Case {
    fn new() -> Self {
        let ws = std::env::temp_dir().join(format!(
            "ta-mcp-handshake-{}-{}",
            std::process::id(),
            crate::provider::adapter::next_session_token()
        ));
        std::fs::create_dir(&ws).unwrap();
        let ws = ws.canonicalize().unwrap();
        let config = crate::model::paths::worker_mcp_config_path(&ws, "owner", "worker");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let executable = std::env::current_exe().unwrap().canonicalize().unwrap();
        std::fs::write(
            &config,
            serde_json::to_vec(&json!({
                "mcpServers": {"team_orchestrator": {
                    "command": executable,
                    "args": ["mcp-server", "--workspace", ws]
                }}
            }))
            .unwrap(),
        )
        .unwrap();
        // Existing managed configurations are 0644, unlike private receipts.
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).unwrap();
        let carrier = crate::platform::process::current_parent_pid().unwrap();
        assert!(carrier > 1);
        let started = Utc::now();
        let state = json!({"agents": {"worker": {
            "provider": "copilot", "mcp_config": config,
            "spawned_at": (started - chrono::Duration::seconds(10)).to_rfc3339(),
            "pane_id": "%1", "pane_pid": carrier
        }}});
        Self {
            ws,
            state,
            started,
        }
    }

    fn path(&self) -> PathBuf {
        self.ws.join(".team/runtime/mcp-handshakes").join(format!(
            "{}.{}.json",
            key("owner", "worker"),
            std::process::id()
        ))
    }

    fn publish(&self) {
        let outcome = publish(&self.ws, "owner", "worker", self.started);
        if outcome.is_err() {
            for event in crate::event_log::EventLog::new(&self.ws).tail(0).unwrap() {
                if event["event"] == "mcp.handshake_evidence_failed" {
                    eprintln!("CONTROLLED_MCP_HANDSHAKE_FAILURE {event}");
                }
            }
        }
        outcome.unwrap();
    }

    fn admission(&self) -> Result<Option<Admission>> {
        preflight(&self.ws, Some("owner"), "worker", &self.state)
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.ws);
    }
}

#[test]
fn issue345_missing_mcp_config_does_not_disable_eager_admission() {
    let mut case = Case::new();
    case.state["agents"]["worker"].as_object_mut().unwrap().remove("mcp_config");
    assert!(case.admission().is_err(), "missing config cannot disable admission");
    for value in [Value::Null, json!(false), json!(""), json!(" ")] {
        case.state["agents"]["worker"]["mcp_config"] = value;
        assert!(case.admission().is_err(), "invalid config cannot disable admission");
    }
}

#[test]
fn missing_handshake_is_unready_then_a_live_scoped_receipt_is_recognized() {
    let case = Case::new();
    assert!(case.admission().is_err());
    case.publish();
    let admission = case
        .admission()
        .unwrap()
        .expect("eager client must require a receipt");
    assert_eq!(admission.server.identity.pid, std::process::id());
}

#[test]
#[ignore = "subprocess helper for PID-isolated publication"]
fn issue372_child_publisher() {
    let ws = PathBuf::from(std::env::var_os("ISSUE372_WORKSPACE").unwrap());
    publish(&ws, "owner", "worker", Utc::now()).unwrap();
}

#[test]
fn issue372_child_publication_and_exit_cannot_clobber_live_server() {
    let case = Case::new();
    case.publish();
    let original = std::fs::read(case.path()).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "mcp_server::readiness::tests::issue372_child_publisher",
        ])
        .env("ISSUE372_WORKSPACE", &case.ws)
        .spawn()
        .unwrap();
    let child_path = case.path().parent().unwrap().join(format!(
        "{}.{}.json",
        key("owner", "worker"),
        child.id()
    ));
    assert!(child.wait().unwrap().success());
    assert!(
        child_path.is_file(),
        "child must really publish its own receipt"
    );
    assert_eq!(std::fs::read(case.path()).unwrap(), original);
    assert_eq!(
        case.admission().unwrap().unwrap().server.identity.pid,
        std::process::id()
    );
    // A dead foreign writer in the old shared slot cannot hide the live receipt either.
    let legacy = case
        .path()
        .parent()
        .unwrap()
        .join(format!("{}.json", key("owner", "worker")));
    std::fs::copy(&child_path, &legacy).unwrap();
    assert!(case.admission().unwrap().is_some());
    std::fs::write(child_path, b"{broken").unwrap();
    std::fs::write(legacy, b"{broken").unwrap();
    assert!(case.admission().unwrap().is_some());
}

#[test]
fn issue372_live_legacy_receipt_is_still_recognized() {
    let case = Case::new();
    case.publish();
    let legacy = case
        .path()
        .parent()
        .unwrap()
        .join(format!("{}.json", key("owner", "worker")));
    std::fs::rename(case.path(), &legacy).unwrap();
    assert!(case.admission().unwrap().is_some());
}

#[test]
fn receipt_cannot_cross_workspace_owner_or_seat() {
    let case = Case::new();
    case.publish();
    assert!(preflight(&case.ws, None, "worker", &case.state).is_err());
    assert!(preflight(&case.ws, Some("other"), "worker", &case.state).is_err());
    let original = std::fs::read(case.path()).unwrap();
    for field in ["workspace", "owner", "agent"] {
        let mut value: Value = serde_json::from_slice(&original).unwrap();
        value[field] = json!("foreign");
        std::fs::write(case.path(), serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(case.admission().is_err(), "foreign {field} cannot admit");
    }
}

#[test]
fn malformed_stale_birth_ancestry_and_image_receipts_refuse() {
    let case = Case::new();
    case.publish();
    let original: Value = serde_json::from_slice(&std::fs::read(case.path()).unwrap()).unwrap();
    let mut changed = Vec::new();
    let mut v = original.clone();
    v["schema"] = json!(u8::MAX);
    changed.push(v);
    let mut v = original.clone();
    v["server"]["identity"]["birth_identity"] = json!("wrong-birth");
    changed.push(v);
    let mut v = original.clone();
    v["server"]["identity"]["executable"] = json!("/not-authorized");
    changed.push(v);
    // Image provenance is deliberately not admission evidence: a live helper keeps its
    // PID/birth/parent across an atomic binary upgrade (host::process::sample_process).
    let mut v = original.clone();
    v["ancestors"][0]["birth"] = json!("reused-parent");
    changed.push(v);
    let mut v = original.clone();
    v["server"]["parent"] = json!(1);
    changed.push(v);
    let mut v = original.clone();
    v["started_at"] = json!("2000-01-01T00:00:00Z");
    changed.push(v);
    for value in changed {
        std::fs::write(case.path(), serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(case.admission().is_err());
    }
    std::fs::write(case.path(), b"{incomplete").unwrap();
    assert!(case.admission().is_err());
}

#[test]
fn changed_current_target_and_new_spawn_do_not_reuse_a_handshake() {
    let mut case = Case::new();
    case.publish();
    case.admission().unwrap().expect("current receipt is initially valid");
    // Preserve launch-generation validation; in-flight injection revalidation is retired.
    case.state["agents"]["worker"]["spawned_at"] =
        json!((Utc::now() + chrono::Duration::seconds(1)).to_rfc3339());
    assert!(case.admission().is_err());
}

#[test]
fn older_helper_cannot_overwrite_a_newer_handshake() {
    let case = Case::new();
    case.publish();
    let original = std::fs::read(case.path()).unwrap();
    publish(
        &case.ws,
        "owner",
        "worker",
        case.started - chrono::Duration::seconds(1),
    )
    .unwrap();
    assert_eq!(std::fs::read(case.path()).unwrap(), original);
}

#[test]
fn issue372_reused_pid_can_replace_an_older_process_receipt() {
    let case = Case::new();
    case.publish();
    let mut receipt = read_json(&case.path(), true).unwrap();
    receipt["server"]["identity"]["birth_identity"] = json!("previous-process");
    receipt["started_at"] = json!((Utc::now() + chrono::Duration::hours(1)).to_rfc3339());
    std::fs::write(case.path(), serde_json::to_vec(&receipt).unwrap()).unwrap();
    case.publish();
    assert!(case.admission().unwrap().is_some());
}

#[test]
fn symlink_and_writable_evidence_are_not_adopted_or_overwritten() {
    let case = Case::new();
    case.publish();
    std::fs::set_permissions(case.path(), std::fs::Permissions::from_mode(0o666)).unwrap();
    assert!(case.admission().is_err());
    std::fs::remove_file(case.path()).unwrap();
    let outside = case.ws.join("outside");
    std::fs::write(&outside, b"untouched").unwrap();
    std::os::unix::fs::symlink(&outside, case.path()).unwrap();
    assert!(case.admission().is_err());
    assert!(publish(&case.ws, "owner", "worker", case.started).is_err());
    assert_eq!(std::fs::read(outside).unwrap(), b"untouched");
    assert!(std::fs::symlink_metadata(case.path())
        .unwrap()
        .file_type()
        .is_symlink());
}

#[test]
fn config_scope_and_authorized_executable_cannot_be_substituted() {
    let case = Case::new();
    case.publish();
    let path = crate::model::paths::worker_mcp_config_path(&case.ws, "owner", "worker");
    let original: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for (index, value) in [(0, "other"), (1, "--other"), (2, "/")] {
        let mut config = original.clone();
        config["mcpServers"]["team_orchestrator"]["args"][index] = json!(value);
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        assert!(case.admission().is_err());
    }
    let mut value = original;
    value["mcpServers"]["team_orchestrator"]["command"] = json!("/bin/sh");
    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(case.admission().is_err());
}

#[test]
fn fake_and_pi_keep_their_existing_non_eager_or_runtime_registry_admission() {
    assert!(!crate::provider::get_adapter(Provider::Fake).requires_worker_mcp_handshake());
    assert!(!crate::provider::get_adapter(Provider::Pi).requires_worker_mcp_handshake());
    assert!(crate::provider::get_adapter(Provider::Copilot).requires_worker_mcp_handshake());
    let case = Case::new();
    for provider in ["fake", "pi"] {
        let mut state = case.state.clone();
        state["agents"]["worker"]["provider"] = json!(provider);
        assert!(preflight(&case.ws, Some("owner"), "worker", &state)
            .unwrap()
            .is_none());
        state["agents"]["worker"]
            .as_object_mut()
            .unwrap()
            .remove("mcp_config");
        assert!(preflight(&case.ws, Some("owner"), "worker", &state)
            .unwrap()
            .is_none());
    }
}

/// The exact receipt shape every server up to 0.7.4 published.
fn legacy_receipt(receipt: &Value) -> Value {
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
        legacy.insert(key.into(), receipt[key].clone());
    }
    legacy.insert("schema".into(), json!(1));
    Value::Object(legacy)
}

#[test]
fn receipts_mark_per_call_forwarding_and_legacy_receipts_stay_readable() {
    let case = Case::new();
    case.publish();
    let carrier = crate::platform::process::current_parent_pid().unwrap();
    let published: Value = serde_json::from_slice(&std::fs::read(case.path()).unwrap()).unwrap();
    let legacy = legacy_receipt(&published);
    assert_ne!(
        published, legacy,
        "a receipt from this build must state that the server forwards each tool call via PATH"
    );
    assert!(
        case.admission().unwrap().is_some(),
        "a forwarding receipt admits"
    );
    assert!(
        scoped_carrier(&case.ws, "owner", "worker", carrier),
        "a forwarding receipt scopes its carrier"
    );
    std::fs::write(case.path(), serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert!(
        case.admission().unwrap().is_some(),
        "a receipt from a 0.7.4 server stays readable"
    );
    assert!(
        scoped_carrier(&case.ws, "owner", "worker", carrier),
        "a 0.7.4 receipt still scopes its carrier"
    );
}
