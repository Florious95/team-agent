//! backend:providers/pi-launch-arguments — only compiler and read-only public plans.
#[path = "support/temp_workspace.rs"]
mod temp_workspace;

use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};
use team_agent::{compiler::compile_role_agent, model::yaml};
use temp_workspace::TempWorkspace;

fn compile(root: &Path, fields: &str) -> Result<yaml::Value, String> {
    let path = root.join("echo.md");
    fs::write(&path, format!("---\n{fields}\n---\nStay literal.\n")).unwrap();
    compile_role_agent(&path, &yaml::Value::Map(vec![]), root.to_str().unwrap())
        .map(|r| r.agent)
        .map_err(|e| e.to_string())
}

#[test]
fn default_pi_compiles_ordered_literal_elements_not_a_command_line() {
    let ws = TempWorkspace::new("m36", "compile");
    let role = compile(&ws, "cli_args:\n  - --offline\n  - --use-theme\n  - 'two words $HOME'\n  - --tui-mode\n  - regular").unwrap();
    assert_eq!(
        role.get("provider").and_then(yaml::Value::as_str),
        Some("pi")
    );
    let list = role.get("cli_args").unwrap().as_list().unwrap();
    let words: Vec<_> = list.iter().map(|arg| arg.as_str().unwrap()).collect();
    assert_eq!(
        words,
        [
            "--offline",
            "--use-theme",
            "two words $HOME",
            "--tui-mode",
            "regular"
        ]
    );
    assert!(compile(&ws, "provider: pi")
        .unwrap()
        .get("cli_args")
        .is_none());
}

#[test]
fn malformed_or_duplicate_yaml_never_silently_disappears() {
    let ws = TempWorkspace::new("m36", "yaml");
    for bad in [
        "cli_args: --offline",
        "cli_args:\n  - true",
        "cli_args:\n  - --offline\ncli_args:\n  - --no-skills",
        "cli_args:\n  - --api-key\n  - PRIVATE_CANARY",
        "cli_args:\n  - --mode\n  - json",
    ] {
        let error = compile(&ws, bad).unwrap_err();
        assert!(
            error.contains("cli_args") && !error.contains("PRIVATE_CANARY"),
            "{error}"
        );
    }
}

fn plan(root: &Path, args: &[&str], ok: bool) -> Value {
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .env_clear()
        .env("HOME", root)
        .env("PATH", "/usr/bin:/bin")
        .current_dir(&work)
        .args(args)
        .args(["--dry-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.success(), ok, "{args:?}: {out:?}");
    assert!(
        fs::read_dir(&work).unwrap().next().is_none(),
        "preview wrote to the workspace"
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], ok);
    assert!(!format!("{out:?}").contains("PRIVATE_CANARY"));
    v
}

#[test]
fn every_named_start_alias_admits_a_single_strict_patch() {
    let ws = TempWorkspace::new("m36", "alias");
    for verb in [
        "start",
        "agent start",
        "agent add",
        "start-agent",
        "add-agent",
    ] {
        let mut args: Vec<_> = verb.split_whitespace().collect();
        args.extend([
            "echo",
            "--provider",
            "pi",
            r#"--cli-args=["--offline","--mode","rpc"]"#,
        ]);
        let p = plan(&ws, &args, true);
        assert_eq!(
            p["steps"][0]["declaration"]["cli_args"],
            json!(["--offline", "--mode", "rpc"])
        );
    }
    let p = plan(
        &ws,
        &[
            "start",
            "echo",
            "--cli-args",
            r#"["--no-themes","--no-skills","--no-prompt-templates"]"#,
        ],
        true,
    );
    assert_eq!(p["steps"][0]["declaration"]["provider"], "pi");
}

#[test]
fn role_patch_is_not_a_general_pi_or_cross_provider_passthrough() {
    let ws = TempWorkspace::new("m36", "deny");
    for bad in [
        r#"null"#,
        "{}",
        r#""--offline""#,
        "[42]",
        r#"[""]"#,
        r#"["--mode",true]"#,
        r#"["--offline",]"#,
        r#"["--use-theme","a\u0000b"]"#,
        r#"["--use-theme","a\nb"]"#,
        r#"["--mode=rpc"]"#,
        r#"["--mode"]"#,
        r#"["--mode","rpc","--tui-mode","regular"]"#,
        r#"["--mode","rpc","--use-theme","dark"]"#,
        r#"["--no-themes","--use-theme","dark"]"#,
        r#"["--tui-mode","other"]"#,
        r#"["--offline","--offline"]"#,
        r#"["--model","PRIVATE_CANARY"]"#,
        r#"["--session","a"]"#,
        r#"["--name","a"]"#,
        r#"["--thinking","off"]"#,
        r#"["--tools","bash"]"#,
        r#"["-e","a"]"#,
        r#"["--"]"#,
        r#"["@file"]"#,
        r#"["install"]"#,
        r#"["a message"]"#,
    ] {
        let v = plan(
            &ws,
            &["start", "echo", "--provider", "pi", "--cli-args", bad],
            false,
        );
        assert!(v.to_string().replace('-', "_").contains("cli_args"), "{v}");
    }
    // Every provider takes native arguments; only Pi reads them against Pi's own closed table.
    for provider in ["pi_tui", "claude", "codex"] {
        let args = [
            "start",
            "echo",
            "--provider",
            provider,
            "--model",
            "m1",
            "--cli-args",
            r#"["--offline"]"#,
        ];
        let p = plan(&ws, &args, true);
        assert_eq!(
            p["steps"][0]["declaration"]["cli_args"],
            json!(["--offline"]),
            "{provider}"
        );
    }
    for verb in ["start", "restart", "agent restart echo", "restart echo"] {
        let mut args: Vec<_> = verb.split_whitespace().collect();
        args.extend(["--cli-args", "[]"]);
        plan(&ws, &args, false);
    }
    plan(
        &ws,
        &["start", "echo", "--cli-args=[]", "--cli-args", "[]"],
        false,
    );
}

#[test]
fn effective_machine_route_cannot_choose_mode_or_override_managed_options() {
    let ws = TempWorkspace::new("m36", "route");
    let dir = ws.join(".team-agent");
    fs::create_dir(&dir).unwrap();
    let args = [
        "start",
        "echo",
        "--provider",
        "pi",
        "--cli-args",
        r#"["--mode","rpc","--offline"]"#,
    ];
    for route in [
        json!(["--no-skills"]),
        json!(["--mode", "rpc"]),
        json!(["--"]),
        json!(["--name", "PRIVATE_CANARY"]),
        json!(["--offline"]),
    ] {
        let config = json!({"schema_version":1,"enabled":true,"providers":{"pi":route}});
        fs::write(dir.join("argv-routing.json"), config.to_string()).unwrap();
        plan(&ws, &args, route == json!(["--no-skills"]));
    }
}
