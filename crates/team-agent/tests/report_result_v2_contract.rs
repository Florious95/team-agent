//! report_result v2 (breaking): status and summary are mandatory, nothing is filled in for the
//! worker, and every refusal leaves the leader inbox, the runtime state and task attribution alone.
//!
//! Written blind from the frozen contract notes, not from the implementation. Calls go through the
//! public JSON-RPC router in process; the real stdio server and leader pane are covered by
//! report_result_v2_stdio.rs.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use hermetic::HermeticTestEnv;
use serde_json::{json, Value};
use serial_test::serial;
use team_agent::mcp_server::{
    dispatch, handle_mcp, normalize_report_envelope, normalize_result_status, tools_contract,
    TeamOrchestratorTools, ToolErrorReason,
};
use team_agent::model::enums::ResultStatus;
use team_agent::model::ids::{AgentId, TeamKey};

const WORKER: &str = "worker_a";
const TEAM: &str = "teamA";
const LISTS: [&str; 5] = ["artifacts", "changes", "tests", "risks", "next_actions"];
const ENVELOPE_MUST_BE_OBJECT: &str = "report_result envelope must be an object";

fn missing(fields: &str) -> String {
    format!(
        "report_result requires non-empty string status and summary; missing or invalid: {fields}"
    )
}

fn conflicting(fields: &str) -> String {
    format!("report_result got conflicting values in envelope and arguments: {fields}")
}

fn not_arrays(fields: &str) -> String {
    format!("report_result list arguments must be arrays: {fields}")
}

fn unsupported_evidence(index: usize) -> String {
    format!(
        "unsupported_test_evidence_schema at tests[{index}]; allowed schema: {}",
        r#"{"status":"executed","command":string,"exit_code":integer,"log_path":string}"#
    )
}

struct Case {
    workspace: PathBuf,
    tools: TeamOrchestratorTools,
    _env: HermeticTestEnv,
}

impl Case {
    fn new(tag: &str) -> Self {
        let env = HermeticTestEnv::enter(tag);
        let workspace = env.workspace(tag);
        team_agent::state::persist::save_runtime_state(
            &workspace,
            &json!({
                "active_team_key": TEAM,
                "teams": {
                    TEAM: {"agents": {WORKER: {"status": "running", "provider": "fake"}}},
                    "teamB": {"agents": {"worker_x": {"status": "running", "provider": "fake"}}}
                }
            }),
        )
        .unwrap();
        let tools = TeamOrchestratorTools::with_identity(
            &workspace,
            Some(AgentId::new(WORKER)),
            Some(TeamKey::new(TEAM)),
        );
        Self {
            workspace,
            tools,
            _env: env,
        }
    }

    fn call(&self, arguments: &Value) -> (bool, Value) {
        call_with(&self.tools, arguments)
    }

    fn records(&self) -> Vec<Value> {
        if !self.workspace.join(".team/inbox").exists() {
            return Vec::new();
        }
        team_agent::inbox_store::read(&self.workspace, "leader", 1_000, Some(TEAM)).unwrap()
            ["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// Everything a refused report must leave alone: all inbox files and the runtime state.
    fn durable(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        read_tree(&self.workspace.join(".team/inbox"), &mut files);
        let state = self.workspace.join(".team/runtime/state.json");
        files.insert(state.clone(), std::fs::read(&state).unwrap());
        files
    }

    fn refuse(&self, arguments: Value, reason: &str, exc_type: &str) -> Value {
        let before = self.durable();
        let (is_error, body) = self.call(&arguments);
        assert!(is_error, "must be refused: {arguments} -> {body}");
        assert_eq!(body["ok"], json!(false), "{arguments} -> {body}");
        assert_eq!(body["reason"], json!(reason), "{arguments} -> {body}");
        assert_eq!(body["exc_type"], json!(exc_type), "{arguments} -> {body}");
        assert!(
            body.get("message_id").is_none(),
            "a refusal names no record: {body}"
        );
        assert_eq!(
            self.durable(),
            before,
            "a refusal must not write anything: {arguments}"
        );
        body
    }

    fn refuse_value(&self, arguments: Value, message: &str) {
        let shown = arguments.to_string();
        let body = self.refuse(arguments, "invalid_tool_arguments", "ValueError");
        assert_eq!(body["message"], json!(message), "{shown}");
        assert_eq!(body["error"], json!(message), "{shown}");
        assert_eq!(
            body["error_code"],
            json!("invalid_tool_arguments"),
            "{shown}"
        );
    }

    /// Accept into an empty inbox: identical reports are deduplicated by the delivery contract,
    /// so table rows must not see each other's records.
    fn accept(&self, arguments: Value) -> Value {
        let inbox = self.workspace.join(".team/inbox");
        if inbox.exists() {
            std::fs::remove_dir_all(inbox).unwrap();
        }
        self.submit(arguments)
    }

    /// Submit a valid report, check the receipt and record, and return the stored envelope.
    fn submit(&self, arguments: Value) -> Value {
        let before = self.records().len();
        let (is_error, body) = self.call(&arguments);
        assert!(!is_error, "must be accepted: {arguments} -> {body}");
        assert_eq!(body["ok"], json!(true), "{body}");
        assert!(
            matches!(body["status"].as_str(), Some("stored" | "reported")),
            "{body}"
        );
        let records = self.records();
        assert_eq!(
            records.len(),
            before + 1,
            "exactly one new record for {arguments}"
        );
        let record = records
            .iter()
            .find(|record| record["message_id"] == body["message_id"])
            .unwrap_or_else(|| panic!("the receipt names the stored record: {body}"));
        assert_eq!(record["sender"], json!(WORKER), "{record}");
        assert_eq!(record["team"], json!(TEAM), "{record}");
        assert_eq!(record["kind"], json!("result"), "{record}");
        let envelope = record["envelope"].clone();
        assert_eq!(
            record["content"], envelope["summary"],
            "the content is the summary: {record}"
        );
        for field in ["task_id", "agent_id"] {
            assert_eq!(
                body[field], envelope[field],
                "the receipt echoes {field}: {body}"
            );
        }
        for field in ["sink", "class", "case_id"] {
            assert_eq!(
                body["presentation"][field], envelope["presentation"][field],
                "the receipt echoes the presentation {field}: {body}"
            );
        }
        envelope
    }
}

fn call_with(tools: &TeamOrchestratorTools, arguments: &Value) -> (bool, Value) {
    let response = handle_mcp(
        tools,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "report_result", "arguments": arguments}}),
    )
    .unwrap()
    .expect("tools/call yields a frame");
    let result = response
        .result
        .expect("a refusal is a tool result, not a protocol error");
    let body = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    (result["isError"] == json!(true), body)
}

fn read_tree(directory: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
    for entry in std::fs::read_dir(directory).into_iter().flatten() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            read_tree(&path, files);
        } else {
            files.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
}

/// A valid minimal report with fields replaced or added.
fn report(changes: Value) -> Value {
    let mut arguments = json!({"status": "success", "summary": "work finished"});
    for (key, value) in changes.as_object().unwrap() {
        arguments[key.as_str()] = value.clone();
    }
    arguments
}

fn without(mut object: Value, key: &str) -> Value {
    object.as_object_mut().unwrap().remove(key);
    object
}

fn non_strings() -> [Value; 5] {
    [
        json!(1),
        json!(true),
        json!(false),
        json!({"value": "success"}),
        json!(["success"]),
    ]
}

fn blanks() -> [Value; 4] {
    [Value::Null, json!(""), json!("   "), json!("\n\t ")]
}

fn warning(code: &str, field: &str) -> Value {
    json!({"code": code, "field": field, "severity": "warning", "advisory": true})
}

fn warnings(envelope: &Value) -> Vec<Value> {
    envelope
        .get("warnings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

// ── tools/list ──────────────────────────────────────────────────────────────

fn assert_v2_report_schema(tool: &Value) {
    let schema = &tool["inputSchema"];
    assert_eq!(schema["type"], json!("object"));
    assert_eq!(schema["additionalProperties"], json!(false));
    assert_eq!(schema["required"], json!(["status", "summary"]));
    let properties = schema["properties"].as_object().unwrap();
    assert_eq!(
        properties
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["status", "summary", "artifacts", "presentation", "task_id"]),
        "exactly five advertised fields; the compatibility fields stay unadvertised"
    );
    for field in ["status", "summary", "task_id"] {
        assert_eq!(properties[field]["type"], json!("string"), "{field}");
    }
    assert_eq!(properties["artifacts"]["type"], json!("array"));
    assert_eq!(
        properties["artifacts"]["items"],
        json!({"type": "object", "additionalProperties": true})
    );
    let presentation = &properties["presentation"];
    assert_eq!(presentation["type"], json!("object"));
    assert_eq!(presentation["additionalProperties"], json!(false));
    assert_eq!(presentation["required"], json!(["sink", "class"]));
    assert_eq!(
        presentation["properties"],
        json!({
            "sink": {"type": "string", "enum": ["leader", "casefile", "silent"]},
            "class": {"type": "string", "enum": ["message", "progress", "stage_result",
                "stage_pass", "bounce", "blocking", "final_review", "timeout"]},
            "case_id": {"type": "string"}
        })
    );
    for combinator in ["oneOf", "anyOf", "allOf", "enum", "not"] {
        assert!(
            schema.get(combinator).is_none(),
            "no top-level {combinator}"
        );
    }
}

#[test]
fn v2_public_contract_advertises_five_report_fields_and_requires_two() {
    let tools = tools_contract();
    let names = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["send_message", "report_result", "get_team_status"]);
    assert_v2_report_schema(&tools[1]);
    assert_eq!(
        tools[1]["description"],
        json!("Report task completion with a durable result envelope. Optional presentation routing controls live leader display, not persistence.")
    );
    assert_eq!(
        tools[0]["inputSchema"]["required"],
        json!(["to", "content"])
    );
    assert_eq!(tools[2]["inputSchema"]["required"], json!([]));
}

#[test]
#[serial(env)]
fn v2_tools_list_serves_the_same_schema_and_only_names_the_team_in_the_description() {
    let case = Case::new("rr2-list");
    let response = handle_mcp(
        &case.tools,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
    )
    .unwrap()
    .unwrap();
    let listed = response.result.unwrap()["tools"]
        .as_array()
        .unwrap()
        .clone();
    let bare = tools_contract();
    assert_eq!(listed.len(), bare.len());
    for (listed, bare) in listed.iter().zip(&bare) {
        assert_eq!(listed["name"], bare["name"]);
        assert_eq!(listed["inputSchema"], bare["inputSchema"]);
        assert_eq!(
            listed["description"],
            json!(format!(
                "{} Team Agent team: {TEAM}.",
                bare["description"].as_str().unwrap()
            ))
        );
    }
    assert_v2_report_schema(&listed[1]);
}

#[cfg(unix)]
#[test]
fn v2_contract_crate_mirror_is_identical_to_the_public_contract() {
    assert_eq!(
        team_agent_contract::orchestration::mcp::tools_contract(),
        Value::Array(tools_contract()),
        "tools-contract.json must mirror the published tool contract"
    );
}

// ── required fields ─────────────────────────────────────────────────────────

#[test]
#[serial(env)]
fn v2_missing_or_invalid_top_level_values_are_refused_and_only_bad_fields_are_named() {
    let case = Case::new("rr2-required");
    case.refuse_value(json!({}), &missing("status, summary"));
    for field in ["status", "summary"] {
        case.refuse_value(without(report(json!({})), field), &missing(field));
        for bad in blanks().into_iter().chain(non_strings()) {
            case.refuse_value(report(json!({field: bad})), &missing(field));
        }
    }
    for bad in blanks().into_iter().chain(non_strings()) {
        case.refuse_value(
            json!({"summary": bad, "status": bad}),
            &missing("status, summary"),
        );
    }
    assert!(
        case.records().is_empty(),
        "no default success or completed report was stored"
    );
}

#[test]
#[serial(env)]
fn v2_envelope_only_reports_are_held_to_the_same_required_fields() {
    let case = Case::new("rr2-required-envelope");
    case.refuse_value(json!({"envelope": {}}), &missing("status, summary"));
    case.refuse_value(json!({"envelope": null}), &missing("status, summary"));
    for field in ["status", "summary"] {
        case.refuse_value(
            json!({"envelope": without(report(json!({})), field)}),
            &missing(field),
        );
        for bad in blanks().into_iter().chain(non_strings()) {
            case.refuse_value(
                json!({"envelope": report(json!({field: bad}))}),
                &missing(field),
            );
        }
    }
    assert!(case.records().is_empty());
}

#[test]
#[serial(env)]
fn v2_a_non_string_on_either_side_is_refused_even_when_the_other_side_is_valid() {
    let case = Case::new("rr2-nonstring");
    for field in ["status", "summary"] {
        for bad in non_strings() {
            let mut in_envelope = report(json!({}));
            in_envelope["envelope"] = json!({field: bad});
            case.refuse_value(in_envelope, &missing(field));
            let mut in_argument = json!({"envelope": report(json!({}))});
            in_argument[field] = bad;
            case.refuse_value(in_argument, &missing(field));
        }
    }
    assert!(case.records().is_empty());
}

#[test]
#[serial(env)]
fn v2_a_blank_side_falls_back_to_the_other_side() {
    let case = Case::new("rr2-fallback");
    for field in ["status", "summary"] {
        let value = report(json!({}))[field].clone();
        for blank in blanks() {
            let mut from_argument = report(json!({}));
            from_argument["envelope"] = json!({field: blank});
            assert_eq!(
                case.accept(from_argument)[field],
                value,
                "{field} from the argument"
            );
            let mut from_envelope = json!({"envelope": report(json!({}))});
            from_envelope[field] = blank;
            assert_eq!(
                case.accept(from_envelope)[field],
                value,
                "{field} from the envelope"
            );
        }
    }
    // The two fields are resolved independently.
    let split = case.accept(json!({"envelope": {"status": "blocked"}, "summary": "waiting"}));
    assert_eq!(
        (&split["status"], &split["summary"]),
        (&json!("blocked"), &json!("waiting"))
    );
}

#[test]
#[serial(env)]
fn v2_legacy_dispatch_enforces_the_same_required_fields() {
    let case = Case::new("rr2-legacy-dispatch");
    let error = dispatch(
        &case.tools,
        &json!({"tool": "report_result", "arguments": {}}),
    )
    .expect_err("a legacy line cannot skip the required check");
    assert_eq!(error.reason, ToolErrorReason::InvalidToolArguments);
    assert_eq!(error.exc_type, "ValueError");
    assert_eq!(error.message, missing("status, summary"));
    assert!(case.records().is_empty());
}

// ── envelope shape and conflicts ────────────────────────────────────────────

#[test]
#[serial(env)]
fn v2_a_non_object_envelope_is_refused_and_null_counts_as_absent() {
    let case = Case::new("rr2-envelope-shape");
    for bad in [
        json!("text"),
        json!(""),
        json!(7),
        json!(true),
        json!(false),
        json!([]),
        json!([{}]),
    ] {
        case.refuse_value(report(json!({"envelope": bad})), ENVELOPE_MUST_BE_OBJECT);
    }
    let stored = case.accept(report(json!({"envelope": null})));
    assert_eq!(stored["summary"], json!("work finished"));
}

#[test]
#[serial(env)]
fn v2_different_values_conflict_without_alias_folding() {
    let case = Case::new("rr2-conflict");
    for (envelope, argument) in [
        ("failed", "success"),
        ("done", "success"),
        ("Success", "success"),
        ("partially-done", "partially_done"),
    ] {
        case.refuse_value(
            report(json!({"status": argument, "envelope": {"status": envelope}})),
            &conflicting("status"),
        );
    }
    case.refuse_value(
        report(json!({"envelope": {"summary": "other work"}})),
        &conflicting("summary"),
    );
    case.refuse_value(
        report(json!({"envelope": {"summary": "other work", "status": "failed"}})),
        &conflicting("status, summary"),
    );
    assert!(case.records().is_empty());
}

#[test]
#[serial(env)]
fn v2_values_equal_after_trimming_are_accepted_and_the_envelope_text_is_stored() {
    let case = Case::new("rr2-trim");
    let stored = case.accept(json!({
        "status": "Done", "summary": "work finished",
        "envelope": {"status": "  Done ", "summary": "\twork finished\n"}
    }));
    assert_eq!(stored["status"], json!("  Done "));
    assert_eq!(stored["summary"], json!("\twork finished\n"));
}

// ── list arguments ──────────────────────────────────────────────────────────

#[test]
#[serial(env)]
fn v2_non_array_list_arguments_are_refused_in_a_fixed_field_order() {
    let case = Case::new("rr2-lists");
    for field in LISTS {
        for bad in [
            json!("text"),
            json!(""),
            json!(3),
            json!(false),
            json!({"path": "a.rs"}),
        ] {
            case.refuse_value(report(json!({field: bad})), &not_arrays(field));
        }
    }
    case.refuse_value(
        report(json!({"next_actions": 1, "risks": {}, "tests": "t", "changes": true, "artifacts": "a"})),
        &not_arrays("artifacts, changes, tests, risks, next_actions"),
    );
    case.refuse_value(
        report(json!({"next_actions": "later", "changes": "edited", "tests": []})),
        &not_arrays("changes, next_actions"),
    );
    // A valid list in the envelope does not excuse a malformed argument.
    case.refuse_value(
        report(json!({"artifacts": "a", "envelope": {"artifacts": [{"path": "a"}]}})),
        &not_arrays("artifacts"),
    );
    assert!(case.records().is_empty());
}

#[test]
#[serial(env)]
fn v2_null_lists_are_absent_and_elements_are_not_type_checked() {
    let case = Case::new("rr2-lists-ok");
    for field in LISTS {
        let stored = case.accept(report(json!({field: null})));
        assert_eq!(stored[field], json!([]), "null {field} counts as not given");
    }
    for field in LISTS {
        let mixed = json!(["plain text", 5, null, {"path": "a.rs"}, ["nested"]]);
        let stored = case.accept(report(json!({field: mixed})));
        assert_eq!(stored[field], mixed, "{field} elements are stored as given");
    }
}

#[test]
#[serial(env)]
fn v2_lists_inside_the_envelope_skip_the_array_check_and_win_over_arguments() {
    let case = Case::new("rr2-envelope-lists");
    let loose = json!({
        "status": "success", "summary": "loose lists", "artifacts": "one.txt",
        "changes": "prose", "tests": "cargo test", "risks": {"level": "high"}, "next_actions": 7
    });
    let stored = case.accept(json!({"envelope": loose}));
    for field in LISTS {
        assert_eq!(stored[field], loose[field], "{field} is stored unchanged");
    }
    for field in LISTS {
        let inside = json!([{"command": "inside", "path": "inside", "description": "inside"}]);
        let stored = case.accept(report(json!({
            field: [{"command": "argument", "path": "argument", "description": "argument"}],
            "envelope": {field: inside}
        })));
        assert_eq!(stored[field], inside, "the envelope's {field} wins");
    }
}

// ── lossless storage and compatibility fields ───────────────────────────────

#[test]
#[serial(env)]
fn v2_minimal_report_is_stored_verbatim_with_only_structural_defaults() {
    let case = Case::new("rr2-minimal");
    for status in [
        "success",
        "done",
        "DONE",
        " Completed ",
        "ok",
        "triage/needs-review#β",
    ] {
        let stored = case.accept(json!({"status": status, "summary": format!("report {status}")}));
        assert_eq!(
            stored["status"],
            json!(status),
            "the status is never rewritten"
        );
        assert_eq!(stored["summary"], json!(format!("report {status}")));
        assert_eq!(stored["task_id"], json!("manual"));
        assert_eq!(stored["agent_id"], json!(WORKER));
        assert_eq!(stored["schema_version"], json!("result_envelope_v1"));
        for field in LISTS {
            assert_eq!(stored[field], json!([]), "{field}");
        }
    }
}

#[test]
#[serial(env)]
fn v2_unadvertised_top_level_fields_are_still_accepted_and_stored() {
    let case = Case::new("rr2-compat");
    let arguments = json!({
        "status": "done", "summary": "old client", "task_id": "task-7", "agent_id": WORKER,
        "artifacts": [{"path": "out.json", "nested": {"n": [1, 2]}}],
        "changes": [{"path": "src/lib.rs", "description": "edited", "extra": true}],
        "tests": [{"command": "cargo test", "status": "executed", "exit_code": 0, "log_path": "t.log"}],
        "risks": [{"severity": "CRITICAL", "description": "kept as written"}],
        "next_actions": [{"todo": "review", "owner": "leader"}]
    });
    let stored = case.accept(arguments.clone());
    for (field, value) in arguments.as_object().unwrap() {
        assert_eq!(
            &stored[field.as_str()],
            value,
            "{field} is stored losslessly"
        );
    }
}

#[test]
#[serial(env)]
fn v2_old_style_envelope_keeps_unknown_fields_and_its_own_status() {
    let case = Case::new("rr2-old-envelope");
    let bundle = json!({"kind": "bundle", "items": [{"n": 7}, {"n": 7}], "none": null});
    let envelope = json!({
        "schema_version": "custom_v9", "status": "done", "summary": "line one\nline two — 完成",
        "task_id": "task-9", "artifacts": [bundle, bundle], "result_route": "pipeline",
        "answer": {"score": 0.875, "labels": ["α", "β"]}, "evidence": [true, null, 42]
    });
    let stored = case.accept(json!({"envelope": envelope}));
    for (field, value) in envelope.as_object().unwrap() {
        assert_eq!(
            &stored[field.as_str()],
            value,
            "{field} is stored losslessly"
        );
    }
    assert_eq!(
        stored["agent_id"],
        json!(WORKER),
        "the captured identity is filled in"
    );
}

#[test]
#[serial(env)]
fn v2_undeclared_top_level_keys_are_ignored() {
    let case = Case::new("rr2-undeclared");
    let stored = case.accept(report(json!({"rr2_undeclared": {"kept": false}})));
    assert!(stored.get("rr2_undeclared").is_none(), "{stored}");
}

#[test]
#[serial(env)]
fn v2_task_attribution_prefers_the_envelope_then_the_argument_then_manual() {
    let case = Case::new("rr2-task");
    let both = case.accept(report(
        json!({"task_id": "argument", "envelope": {"task_id": "envelope"}}),
    ));
    assert_eq!(both["task_id"], json!("envelope"));
    assert_eq!(
        case.accept(report(json!({"task_id": "argument"})))["task_id"],
        json!("argument")
    );
    assert_eq!(
        case.accept(report(json!({"task_id": ""})))["task_id"],
        json!("manual")
    );
}

// ── order of checks ─────────────────────────────────────────────────────────

#[test]
#[serial(env)]
fn v2_checks_run_in_contract_order_and_report_only_the_first_failure() {
    let case = Case::new("rr2-order");
    let mut arguments = json!({
        "agent_id": "forged", "team_id": "teamB", "envelope": "not an object",
        "artifacts": "x", "tests": [{"status": "executed"}],
        "presentation": {"sink": "bogus", "class": "message"}
    });
    case.refuse(arguments.clone(), "mcp.scope_refused", "IdentityError");
    arguments["agent_id"] = json!(WORKER);
    case.refuse(arguments.clone(), "mcp.scope_refused", "McpScopeRefused");
    arguments = without(arguments, "team_id");
    case.refuse_value(arguments.clone(), ENVELOPE_MUST_BE_OBJECT);
    arguments["envelope"] = json!({"status": "failed"});
    arguments["status"] = json!("success");
    case.refuse_value(arguments.clone(), &missing("summary"));
    arguments["summary"] = json!("ordered");
    case.refuse_value(arguments.clone(), &conflicting("status"));
    arguments["envelope"] = json!({"status": "success"});
    case.refuse_value(arguments.clone(), &not_arrays("artifacts"));
    arguments["artifacts"] = json!([]);
    let body = case.refuse(
        arguments.clone(),
        "invalid_tool_arguments",
        "UnsupportedTestEvidenceSchema",
    );
    assert_eq!(body["message"], json!(unsupported_evidence(0)));
    arguments["tests"] = json!([{"command": "cargo test", "status": "passed"}]);
    let body = case.refuse(
        arguments.clone(),
        "invalid_tool_arguments",
        "PresentationError",
    );
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .starts_with("invalid presentation: "),
        "{body}"
    );
    arguments["presentation"] = json!({"sink": "leader", "class": "message"});
    case.accept(arguments);
}

#[test]
#[serial(env)]
fn v2_an_unavailable_team_is_reported_before_argument_errors() {
    let env = HermeticTestEnv::enter("rr2-no-team");
    let workspace = env.workspace("rr2-no-team");
    let runtime = workspace.join(".team/runtime");
    std::fs::create_dir_all(&runtime).unwrap();
    std::fs::write(runtime.join("state.json"), r#"{"agents":{}}"#).unwrap();
    let tools = TeamOrchestratorTools::with_identity(&workspace, Some(AgentId::new(WORKER)), None);
    for arguments in [json!({}), json!({"envelope": "bad"}), report(json!({}))] {
        let (is_error, body) = call_with(&tools, &arguments);
        assert!(is_error, "{body}");
        assert_eq!(
            body["reason"],
            json!("internal_runtime_error"),
            "{arguments} -> {body}"
        );
        assert_eq!(
            body["message"],
            json!("captured team is unavailable"),
            "{arguments} -> {body}"
        );
    }
    assert!(!workspace.join(".team/inbox").exists());
}

#[test]
#[serial(env)]
fn v2_unsupported_test_evidence_names_the_offending_index() {
    let case = Case::new("rr2-evidence");
    let good = json!({"command": "a", "status": "passed"});
    for bad in [
        json!({"status": "executed", "command": "a", "exit_code": "0", "log_path": "l"}),
        json!({"status": "executed", "command": "a", "exit_code": 0}),
        json!({"status": "executed", "exit_code": 0, "log_path": "l"}),
        json!({"status": "maybe", "command": "a"}),
    ] {
        for arguments in [
            report(json!({"tests": [good, bad]})),
            json!({"envelope": report(json!({"tests": [good, bad]}))}),
        ] {
            let body = case.refuse(
                arguments,
                "invalid_tool_arguments",
                "UnsupportedTestEvidenceSchema",
            );
            assert_eq!(body["message"], json!(unsupported_evidence(1)));
        }
    }
}

// ── refusals leave no trace ─────────────────────────────────────────────────

#[test]
#[serial(env)]
fn v2_a_refused_report_can_be_corrected_and_does_not_claim_its_task() {
    let case = Case::new("rr2-retry");
    for refused in [
        json!({"summary": "retry", "task_id": "refused-task"}),
        json!({"summary": "retry", "status": " ", "task_id": "refused-task"}),
        json!({"summary": "retry", "status": "done", "task_id": "refused-task", "envelope": {"status": "success"}}),
        json!({"summary": "retry", "status": "done", "task_id": "refused-task", "artifacts": "a.txt"}),
    ] {
        case.refuse(refused, "invalid_tool_arguments", "ValueError");
    }
    let stored = case.submit(json!({"status": "done", "summary": "retry"}));
    assert_eq!(
        stored["task_id"],
        json!("manual"),
        "a refused report does not change attribution"
    );
    assert_eq!(
        case.records().len(),
        1,
        "only the corrected report is stored"
    );
}

// ── advisory warnings ───────────────────────────────────────────────────────

#[test]
#[serial(env)]
fn v2_test_warnings_require_a_supplied_tests_field() {
    let case = Case::new("rr2-warn-absent");
    for status in ["success", "done", "partial", "blocked", "failed", "weird"] {
        for arguments in [
            json!({"status": status, "summary": "no tests field"}),
            json!({"status": status, "summary": "null tests field", "tests": null}),
            json!({"envelope": {"status": status, "summary": "envelope without tests"}}),
        ] {
            let stored = case.accept(arguments);
            assert_eq!(warnings(&stored), Vec::<Value>::new(), "{stored}");
        }
    }
}

#[test]
#[serial(env)]
fn v2_supplied_tests_drive_warnings_through_the_alias_view_only() {
    let case = Case::new("rr2-warn-present");
    let unproven = warning("result_success_without_executed_tests", "tests");
    let unverified = warning("result_not_verified", "tests");
    let not_run = json!({"command": "a", "status": "not_run"});
    let passed = json!({"command": "b", "status": "passed"});
    let executed =
        json!({"command": "c", "status": "executed", "exit_code": 0, "log_path": "c.log"});
    let table = [
        ("success", json!([]), Some(&unproven)),
        ("done", json!([]), Some(&unproven)),
        ("success", json!([not_run]), Some(&unproven)),
        ("success", json!([not_run, passed]), None),
        ("success", json!([executed]), None),
        ("partial", json!([]), Some(&unverified)),
        ("blocked", json!([]), Some(&unverified)),
        ("partial", json!([passed, not_run]), Some(&unverified)),
        ("blocked", json!([passed]), None),
        ("weird", json!([]), Some(&unverified)),
        ("failed", json!([]), None),
        ("error", json!([not_run]), None),
    ];
    for (status, tests, expected) in table {
        for arguments in [
            json!({"status": status, "summary": "tests given", "tests": tests}),
            json!({"envelope": {"status": status, "summary": "tests given", "tests": tests}}),
        ] {
            let stored = case.accept(arguments);
            assert_eq!(
                stored["status"],
                json!(status),
                "a warning never rewrites the status"
            );
            assert_eq!(
                warnings(&stored),
                expected.cloned().into_iter().collect::<Vec<_>>(),
                "{stored}"
            );
        }
    }
}

#[test]
#[serial(env)]
fn v2_change_warnings_do_not_depend_on_tests_and_append_without_duplicates() {
    let case = Case::new("rr2-warn-changes");
    let undescribed = warning("result_change_missing_description", "changes");
    let stored = case.accept(report(json!({"changes": [{"path": "a.rs"}]})));
    assert_eq!(warnings(&stored), vec![undescribed.clone()]);
    let stored = case.accept(report(
        json!({"changes": [{"path": "a.rs", "description": "edited"}]}),
    ));
    assert_eq!(warnings(&stored), Vec::<Value>::new());
    let own = json!({"code": "caller_note", "field": "summary"});
    let stored = case.accept(json!({"envelope": report(json!({
        "changes": [{"path": "a.rs"}], "warnings": [own, undescribed]
    }))}));
    assert_eq!(warnings(&stored), vec![own.clone(), undescribed.clone()]);
    let stored = case.accept(json!({"envelope": report(json!({
        "changes": [{"path": "a.rs"}], "warnings": [own]
    }))}));
    assert_eq!(warnings(&stored), vec![own, undescribed]);
}

// ── normalized view (public library) ────────────────────────────────────────

#[test]
fn v2_missing_status_reads_partial_and_known_aliases_keep_their_meaning() {
    for blank in [None, Some(""), Some("   ")] {
        assert_eq!(
            normalize_result_status(blank),
            ResultStatus::Partial,
            "{blank:?}"
        );
    }
    for (expected, aliases) in [
        (
            ResultStatus::Success,
            &[
                "success",
                "ok",
                "DONE",
                "complete",
                "completed",
                "passed",
                " pass ",
            ][..],
        ),
        (ResultStatus::Blocked, &["blocked", "block"][..]),
        (ResultStatus::Failed, &["failed", "fail", "error"][..]),
        (
            ResultStatus::Partial,
            &[
                "partial",
                "Partially-Done",
                "partially done",
                "partiallydone",
                "weird",
            ][..],
        ),
    ] {
        for alias in aliases {
            assert_eq!(normalize_result_status(Some(*alias)), expected, "{alias}");
        }
    }
}

#[test]
fn v2_missing_summary_reads_empty_and_the_normalizer_never_refuses() {
    for envelope in [
        json!({}),
        json!({"summary": null, "status": null}),
        json!({"summary": "   "}),
    ] {
        let view = normalize_report_envelope(&envelope);
        assert_eq!(view.summary, "", "{envelope}");
        assert_eq!(view.status, ResultStatus::Partial, "{envelope}");
        assert_eq!(view.schema_version, "result_envelope_v1");
        assert_eq!(view.task_id.as_str(), "manual");
        assert_eq!(view.agent_id.as_str(), "unknown");
        assert!(view.presentation_error.is_none());
    }
}
