#![cfg(unix)]
//! Public CLI and stdio MCP projections of the same durable send protocol.
#[path = "fixtures/wp_msg/rig.rs"]
mod rig;
use rig::{
    Adapter::{self, Cli, Mcp},
    Rig,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

// CLI pretty JSON is sorted recursively. MCP content[0].text preserves
// insertion order. Check the actual parsed wire order, not a reserialization.
fn keys(a: Adapter, v: &Value, wire_order: &str) {
    let mut expected: Vec<_> = wire_order.split_whitespace().collect();
    if a == Cli {
        expected.sort_unstable();
    }
    let got: Vec<_> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(got, expected, "{a:?} receipt key order: {v}");
}
#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Physical,
    Mailbox,
    Replay,
}
use Phase::*;

fn receipt(a: Adapter, r: &Value, seat: &str, phase: Phase, rig: &Rig) {
    let mut fields = "ok status stored recipient message_id accepted duplicate live record_ref dedupe_key anonymous_dedupe_window".to_string();
    if phase != Mailbox {
        fields.push_str(" submission");
        assert_eq!(r["submission"], "physical", "{r}");
    }
    if phase == Physical {
        fields.push_str(" delivery pane_id dialect");
        assert_eq!(r["delivery"], "physical");
        assert_eq!(r["pane_id"], rig.pane);
        assert_eq!(r["dialect"], "enter");
    }
    keys(a, r, &fields);
    keys(a, &r["record_ref"], "segment seq offset length checksum");
    assert_eq!(r["ok"], true);
    assert_eq!(r["stored"], true);
    assert_eq!(r["recipient"], seat);
    assert_eq!(
        r["status"],
        if phase == Physical { "sent" } else { "stored" }
    );
    assert_eq!(r["live"], phase == Physical);
    assert_eq!(r["duplicate"], phase == Replay);
    assert_eq!(r.get("accepted"), Some(&Value::Null));
    assert_eq!(r["anonymous_dedupe_window"], 1024);
}

// Reconstruct the C3 line without the station's codec or token formatter.
// Bind only created_at, generated ID, and canonical workspace from the fixture.
fn c3(
    rig: &Rig,
    a: Adapter,
    seat: &str,
    body: &str,
    mailbox: bool,
    explicit: Option<&str>,
    r: &Value,
) {
    let messages = rig.messages(&rig.w, seat);
    let found: Vec<_> = messages.iter().filter(|m| m["content"] == body).collect();
    assert_eq!(found.len(), 1, "{messages:?}");
    let m = found[0];
    let id = r["message_id"].as_str().unwrap();
    if let Some(id0) = explicit {
        assert_eq!(id, id0);
    } else {
        let parts: Vec<_> = id.split('-').collect();
        assert_eq!(parts.len(), 4, "{id}");
        assert_eq!(parts[0], "inbox");
        assert!(
            parts[1..].iter().all(|part| part.parse::<u64>().is_ok()),
            "{id}"
        );
    }
    let at = m["created_at"].as_str().unwrap();
    assert_eq!(
        chrono::DateTime::parse_from_rfc3339(at)
            .unwrap()
            .offset()
            .local_minus_utc(),
        0
    );
    let sender = if a == Cli { "operator" } else { "src" };
    let provenance =
        json!({"authority":if a==Cli {"operator"} else {"seat"},"sender":sender,"team":"alpha"});
    let mut data = json!({});
    if explicit.is_some() {
        data["request_id"] = json!(id);
    } else {
        data["provenance"] = provenance.clone();
    }
    for (key, val) in [
        ("message_id", id),
        ("created_at", at),
        ("sender", sender),
        ("recipient", seat),
        ("content", body),
        ("team", "alpha"),
    ] {
        data[key] = json!(val);
    }
    data["submission_tracking"] = json!(1);
    if a == Mcp {
        data["origin_workspace"] = json!(rig.w);
        data["origin_team"] = json!("alpha");
    }
    data["presentation"] =
        json!({"sink":if mailbox {"casefile"} else {"leader"}, "class":"message"});
    if explicit.is_some() {
        data["provenance"] = provenance;
    }
    let raw = fs::read(
        rig.w
            .join(format!(".team/inbox/alpha/{seat}/00000001.jsonl")),
    )
    .unwrap();
    let mut offset = 0;
    let mut seq = 0u64;
    let line = raw
        .split_inclusive(|b| *b == b'\n')
        .find(|line| {
            seq += 1;
            let f: Value = serde_json::from_slice(line).unwrap();
            if f["data"]["message_id"] == id {
                return true;
            }
            offset += line.len();
            false
        })
        .expect("receipt must refer to a committed C3 frame");
    let tag = "station.inbox-commit.v1";
    let encoded = serde_json::to_vec(&data).unwrap();
    let mut h = Sha256::new();
    h.update(b"team-agent/inbox/v1\0");
    h.update(seq.to_be_bytes());
    for field in ["message", tag] {
        h.update((field.len() as u16).to_be_bytes());
        h.update(field.as_bytes());
    }
    h.update([0, 0]);
    h.update((encoded.len() as u64).to_be_bytes());
    h.update(&encoded);
    let sum = format!("{:x}", h.finalize());
    let frame =
        json!({"v":1,"kind":"message","requires":[tag],"seq":seq,"data":data,"checksum":sum});
    assert_eq!(std::str::from_utf8(line).unwrap(), format!("{frame}\n"));
    data["kind"] = frame["kind"].clone();
    for k in ["submission_tracking", "request_id", "provenance"] {
        data.as_object_mut().unwrap().remove(k);
    }
    assert_eq!(m, &data);
    assert_eq!(
        r["record_ref"],
        json!({"segment":1,"seq":seq,"offset":offset,"length":line.len(),"checksum":sum})
    );
    assert_eq!(
        r["dedupe_key"],
        format!("ss1:1:{seq}:{offset}:{}:{sum}", line.len())
    );
}

#[test]
fn normal_send_table_on_cli_and_stdio_mcp() {
    for a in [Cli, Mcp] {
        let mut rig = Rig::receipts(a);
        rig.live();
        for (to, body, mailbox, targets) in [
            ("r1", "physical single", false, vec!["r1"]),
            ("r2,r1,r2", "ordered fanout", true, vec!["r2", "r1"]),
            (
                "*",
                "scoped broadcast",
                true,
                if a == Cli {
                    vec!["off", "r1", "r2", "src"]
                } else {
                    vec!["off", "r1", "r2"]
                },
            ),
            ("off", "stopped receiver", true, vec!["off"]),
        ] {
            let before = rig.trace();
            let res = rig.send(a, to, body, mailbox, None, false);
            let rows = if targets.len() > 1 {
                keys(a, &res, "ok status sent stored results messages"); // field name, never F9's count
                assert_eq!(res["ok"], true);
                assert_eq!(res["status"], "stored");
                assert_eq!(res["stored"], targets.len());
                assert_eq!(res["results"], res["messages"]);
                res["results"].as_array().unwrap().clone()
            } else {
                vec![res]
            };
            assert_eq!(rows.len(), targets.len());
            for (row, seat) in rows.iter().zip(targets) {
                receipt(a, row, seat, if mailbox { Mailbox } else { Physical }, &rig);
                c3(&rig, a, seat, body, mailbox, None, row);
            }
            if mailbox {
                assert_eq!(rig.trace(), before);
            } else {
                assert_eq!(rig.trace(), b"paste-buffer\nsend-keys\n");
            }
            if to == "*" && a == Mcp {
                assert!(rig.messages(&rig.w, "src").is_empty());
            }
        }
    }
}

fn legacy(w: &Path) -> [std::path::PathBuf; 2] {
    let files =
        ["coordinator.pid", "coordinator.json"].map(|name| w.join(".team/runtime").join(name));
    fs::write(&files[0], b"not-a-pid").unwrap();
    fs::write(&files[1], b"{}").unwrap();
    files
}
fn refusal(v: &Value, why: &str, invalid: &str) {
    assert_eq!(v["reason"], why, "{v}");
    assert_eq!(v["error_code"], why);
    assert_eq!(v["ok"], false);
    assert_eq!(v["status"], "refused");
    assert_eq!(v["stored"], false);
    assert_eq!(v.get("accepted"), Some(&Value::Null));
    assert_eq!(v["invalid_targets"], json!([invalid]));
    assert_eq!(v["invalid_details"][0]["reason"], why);
    assert!(v.get("results").is_none());
}
#[test]
fn invalid_fanout_does_not_retire_or_write_a_valid_prefix() {
    for a in [Cli, Mcp] {
        let rig = Rig::receipts(a);
        let [pid, meta] = legacy(&rig.w);
        let v = rig.send(a, "r1,absent,r2", "must not commit", true, None, true);
        refusal(&v, "name_not_resolvable", "absent");
        assert_eq!(v["not_attempted"], json!(["r1", "r2"]));
        assert!(!rig.w.join(".team/inbox").exists());
        for id in ["r1", "r2", "off", "src"] {
            assert!(rig.messages(&rig.w, id).is_empty());
        }
        assert_eq!(fs::read(pid).unwrap(), b"not-a-pid");
        assert_eq!(fs::read(meta).unwrap(), b"{}");
        assert!(rig.trace().is_empty());
    }
}
#[test]
fn explicit_id_and_ss1_replay_the_physical_submission_without_repasting() {
    let mut rig = Rig::receipts(Cli);
    rig.live();
    let body = "submit only once";
    let stable = "fixed-message";
    let first = rig.send(Cli, "r1", body, false, Some(stable), false);
    receipt(Cli, &first, "r1", Physical, &rig);
    c3(&rig, Cli, "r1", body, false, Some(stable), &first);
    let path = rig.w.join(".team/inbox/alpha/r1/00000001.jsonl");
    let original = fs::read(&path).unwrap();
    let trace = rig.trace();
    assert_eq!(trace, b"paste-buffer\nsend-keys\n");
    for key in [stable, first["dedupe_key"].as_str().unwrap()] {
        let r = rig.send(Cli, "r1", body, false, Some(key), false);
        receipt(Cli, &r, "r1", Replay, &rig);
        for k in ["message_id", "record_ref", "dedupe_key"] {
            assert_eq!(r[k], first[k]);
        }
        c3(&rig, Cli, "r1", body, false, Some(stable), &r);
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(rig.trace(), trace);
    }
}
#[test]
fn admitted_stopped_mailbox_cleans_stale_coordinator_markers() {
    for a in [Cli, Mcp] {
        let rig = Rig::receipts(a);
        let files = legacy(&rig.w);
        let body = "keep this offline";
        let r = rig.send(a, "off", body, true, None, false);
        receipt(a, &r, "off", Mailbox, &rig);
        c3(&rig, a, "off", body, true, None, &r);
        assert!(
            files.iter().all(|f| !f.exists()),
            "admitted mailbox did not retire legacy files"
        );
        assert!(rig.trace().is_empty());
    }
}
#[test]
fn refusal_codes_and_exit_status_preserve_operator_and_worker_scope() {
    let rig = Rig::receipts(Mcp);
    let w2 = rig.workspace("w2");
    let foreign = format!("{}::alpha/r2", w2.display());
    let path = rig.w.join(".team/runtime/state.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["teams"]["beta"] = json!({"team_id":"beta","agents":{"r2":{"status":"stopped"}}});
    fs::write(path, state.to_string()).unwrap();
    for a in [Cli, Mcp] {
        for (to, why) in [
            ("absent", "name_not_resolvable"),
            ("alpha//r1", "name_invalid"),
        ] {
            refusal(&rig.send(a, to, "bad address", true, None, true), why, to);
        }
    }
    for (to, why) in [
        ("src", "self_target"),
        ("beta/r2", "peer_not_in_scope"),
        (foreign.as_str(), "peer_not_in_scope"),
    ] {
        refusal(
            &rig.send(Mcp, to, "no authority", true, None, true),
            why,
            to,
        );
    }
    // JSON-RPC returns a successful response containing isError=true; the
    // single-call compatibility wire instead exits 2 for a dispatch error.
    let raw = rig.mcp(
        &rig.w,
        &json!({"tool":"send_message","arguments":{"to":"src","content":"no authority"}}),
    );
    refusal(&rig::payload(raw, 2), "self_target", "src");
    // A matching roster in another workspace does not own this caller pane.
    let wrong_workspace = rig.mcp(
        &w2,
        &json!({"tool":"send_message","arguments":{"to":"r2","content":"no authority","mailbox":true}}),
    );
    let denied = rig::payload(wrong_workspace, 2);
    assert_eq!(denied["reason"], "mcp.scope_refused", "{denied}");
    assert_eq!(denied["expected_agent_id"], "<missing>");
    for w in [&rig.w, &w2] {
        assert!(!w.join(".team/inbox").exists());
    }
    for (to, w, seat) in [("src", &rig.w, "src"), (foreign.as_str(), &w2, "r2")] {
        let r = rig.send(Cli, to, "operator allowed", true, None, false);
        receipt(Cli, &r, seat, Mailbox, &rig);
        assert_eq!(rig.messages(w, seat)[0]["message_id"], r["message_id"]);
    }
}

// ──────────── M32 lock S4: an unretirable legacy coordinator never gates delivery ────────────

/// A `coordinator.pid` that is a non-empty directory: retirement can neither read nor
/// unlink it, so `retire_legacy_coordinator` fails for this workspace.
fn unretirable(w: &Path) -> std::path::PathBuf {
    let pid = w.join(".team/runtime/coordinator.pid");
    fs::create_dir_all(pid.join("keep")).unwrap();
    pid
}

fn warning_lines(stderr: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter(|line| line.starts_with("Warning: "))
        .map(str::to_owned)
        .collect()
}

#[test]
fn m32_an_unretirable_legacy_coordinator_warns_once_and_still_delivers() {
    let mut rig = Rig::receipts(Cli);
    rig.live();
    let marker = unretirable(&rig.w);
    let body = "m32 deliver despite the legacy marker";
    let out = rig.cli(&rig.w, &["send", "--detail", "--targets", "r1", body]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(0), "{}\n{stderr}", String::from_utf8_lossy(&out.stdout));
    let r: Value = serde_json::from_slice(&out.stdout).expect("stdout stays one JSON document");
    receipt(Cli, &r, "r1", Physical, &rig);
    c3(&rig, Cli, "r1", body, false, None, &r);
    assert_eq!(rig.trace(), b"paste-buffer\nsend-keys\n");
    let warnings = warning_lines(&out.stderr);
    assert_eq!(warnings.len(), 1, "{stderr}");
    assert!(warnings[0].ends_with("; delivering anyway."), "{stderr}");
    assert!(marker.is_dir(), "the unretirable marker is left as it was");
}

#[test]
fn m32_only_the_unretirable_workspace_warns_and_every_recipient_is_stored() {
    let rig = Rig::receipts(Cli);
    let w2 = rig.workspace("w2");
    unretirable(&rig.w);
    let foreign = format!("{}::alpha/off", w2.display());
    let out = rig.cli(&rig.w, &["send", "--detail", "--targets", &format!("off,{foreign}"), "m32 both", "--mailbox"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(0), "{}\n{stderr}", String::from_utf8_lossy(&out.stdout));
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["stored"], 2, "{r}");
    assert_eq!(warning_lines(&out.stderr).len(), 1, "{stderr}");
    for w in [&rig.w, &w2] {
        assert_eq!(rig.messages(w, "off").len(), 1);
    }
}

#[test]
fn m32_a_team_tool_send_is_not_refused_by_an_unretirable_coordinator() {
    let rig = Rig::receipts(Mcp);
    unretirable(&rig.w);
    let r = rig.send(Mcp, "off", "m32 tool send", true, None, false);
    receipt(Mcp, &r, "off", Mailbox, &rig);
    assert_eq!(rig.messages(&rig.w, "off")[0]["message_id"], r["message_id"]);
}

/// Guard: the `--bare` admission checks that share the per-workspace step stay refusals.
#[test]
fn m32_bare_checks_still_refuse_beside_an_unretirable_coordinator() {
    let rig = Rig::receipts(Cli);
    unretirable(&rig.w);
    let out = rig.cli(&rig.w, &["send", "--bare", "leader", "/status"]);
    let all = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert_ne!(out.status.code(), Some(0), "{all}");
    assert!(all.contains("--bare requires a non-leader worker"), "{all}");
    assert!(!rig.w.join(".team/inbox").exists(), "{all}");
}
