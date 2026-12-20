//! Public host-global storage and pre-spawn typed-refusal contracts, not live inference.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "support/hermetic.rs"]
mod hermetic;
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

const CHILD: &str = "TEAM_AGENT_TEST_LEADER_PROMPT_CLI_CHILD";
const SENTINEL: &str = "LEADER_ONLY_SENTINEL_309_🙂";
struct Fixture {
    root: PathBuf,
    home: PathBuf,
    cwd: PathBuf,
    _boundary: hermetic::HermeticTestEnv,
}
impl Fixture {
    fn new() -> Self {
        assert!(
            std::env::var_os(CHILD).is_some(),
            "fixture requires an isolated test process"
        );
        let boundary = hermetic::HermeticTestEnv::enter("leader-prompt-cli");
        let root = boundary.root().to_path_buf();
        // The shared guard seeds a registry under its own HOME. CLI absence
        // contracts use a separate, initially empty HOME under the owned root.
        let home = root.join("cli-home");
        let cwd = boundary.workspace("project");
        fs::create_dir(&home).unwrap();
        Self {
            root,
            home,
            cwd,
            _boundary: boundary,
        }
    }
    fn path(&self) -> PathBuf {
        self.home.join(".team-agent/leader-prompt.txt")
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command
            .current_dir(&self.cwd)
            .args(args)
            .env("HOME", &self.home)
            .env_remove("USERPROFILE")
            .env("TEAM_AGENT_CLI_ARGV_ROUTING", "off");
        for key in hermetic::CALLER_IDENTITY_ENVS {
            command.env_remove(key);
        }
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        let output = self.command(args).output().unwrap();
        assert!(
            !self.cwd.join(".team").exists(),
            "global command created workspace apparatus: {args:?}"
        );
        output
    }
    fn set(&self, text: &str) {
        let output = self.run(&["leader-role", "set", "--json", "--", text]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains(text));
    }
}
// Never mutate the integration runner's process-global HOME in parallel tests.
// Each body enters the shared guard only inside a one-test child process.
fn in_isolated_case(name: &str) -> bool {
    if std::env::var(CHILD).ok().as_deref() == Some(name) {
        return true;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, name)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "isolated CLI contract failed: {:?}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}
fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn retired_leader_prompt_refuses_even_writes_and_points_to_leader_role() {
    if !in_isolated_case("retired_leader_prompt_refuses_even_writes_and_points_to_leader_role") {
        return;
    }
    let f = Fixture::new();
    for args in [
        &["leader-prompt", "--help"][..],
        &["leader-prompt", "show", "--json"],
        &["leader-prompt", "set", "--", SENTINEL],
        &["leader-prompt", "clear"],
    ] {
        let out = f.run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        let message = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            message.contains("retired") && message.contains("team-agent leader-role"),
            "{message}"
        );
        assert!(
            !message.contains(SENTINEL) && !message.contains("team-agent leader-prompt --help")
        );
        assert!(!f.home.join(".team-agent").exists());
    }
}

#[test]
fn leader_role_reads_existing_settings_without_migrating_or_echoing_them() {
    if !in_isolated_case("leader_role_reads_existing_settings_without_migrating_or_echoing_them") {
        return;
    }
    let f = Fixture::new();
    fs::create_dir(f.path().parent().unwrap()).unwrap();
    fs::write(f.path(), SENTINEL).unwrap();
    let show = f.run(&["leader-role", "show", "--json"]);
    assert!(show.status.success(), "{show:?}");
    assert_eq!(
        json(&show),
        serde_json::json!({"configured":true, "role":SENTINEL, "config_path":f.path()})
    );
    let old = f.run(&["leader-prompt", "clear"]);
    assert_eq!(old.status.code(), Some(2));
    assert_eq!(fs::read_to_string(f.path()).unwrap(), SENTINEL);
    let append = f.run(&["leader-role", "append", "--", "Always use concise prose."]);
    assert!(append.status.success(), "{append:?}");
    assert_eq!(
        String::from_utf8(append.stdout).unwrap(),
        format!(
            "Leader role append: configured=true; config={}\n",
            f.path().display()
        )
    );
    assert_eq!(
        fs::read_to_string(f.path()).unwrap(),
        format!("{SENTINEL}\n\nAlways use concise prose.")
    );
}

#[test]
fn leader_prompt_absent_show_clear_help_do_not_create_any_host_or_workspace_files() {
    if !in_isolated_case(
        "leader_prompt_absent_show_clear_help_do_not_create_any_host_or_workspace_files",
    ) {
        return;
    }
    let f = Fixture::new();
    for args in [
        vec!["leader-role"],
        vec!["leader-role", "show"],
        vec!["leader-role", "clear", "--json"],
        vec!["leader-role", "--help"],
    ] {
        let output = f
            .command(&args)
            .env("PATH", f.root.join("no-tools"))
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(!f.home.join(".team-agent").exists());
        assert!(!f.cwd.join(".team").exists());
    }
    let output = f.run(&["leader-role", "show", "--json"]);
    let value = json(&output);
    assert_eq!(value["configured"], false);
    assert_eq!(value["role"], "");
    assert!(value.get("prompt").is_none());
    assert_eq!(value["config_path"], f.path().to_str().unwrap());
}
#[test]
fn leader_prompt_persists_exact_bytes_across_processes_and_cwds_without_mutation_echo() {
    if !in_isolated_case(
        "leader_prompt_persists_exact_bytes_across_processes_and_cwds_without_mutation_echo",
    ) {
        return;
    }
    let f = Fixture::new();
    let text = "  literal --help --json\r\nquote\"\\\t🙂\n";
    f.set(text);
    assert_eq!(f.run(&["leader-role"]).stdout, text.as_bytes());
    let other = f.root.join("other-project");
    fs::create_dir(&other).unwrap();
    let output = f
        .command(&["leader-role", "show", "--json"])
        .current_dir(&other)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(json(&output)["role"], text);
    assert!(!other.join(".team").exists());
    let output = f.run(&["leader-role", "append", "--json", "--", "--help"]);
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("--help"));
    assert_eq!(
        fs::read(f.path()).unwrap(),
        format!("{text}\n\n--help").as_bytes()
    );
    let output = f.run(&["leader-role", "set", "--", "--json"]);
    assert!(output.status.success());
    assert_eq!(fs::read(f.path()).unwrap(), b"--json");
    let input = f.root.join("input with 中文.txt");
    fs::write(&input, text).unwrap();
    let output = f.run(&["leader-role", "set", "--file", input.to_str().unwrap()]);
    assert!(output.status.success());
    fs::write(&input, "changed source, not a permanent reference").unwrap();
    assert_eq!(f.run(&["leader-role", "show"]).stdout, text.as_bytes());
    assert!(f.run(&["leader-role", "clear"]).status.success());
    assert!(!f.path().exists());
}
#[test]
fn leader_prompt_errors_keep_old_text_and_report_actual_io_without_echo() {
    if !in_isolated_case("leader_prompt_errors_keep_old_text_and_report_actual_io_without_echo") {
        return;
    }
    let f = Fixture::new();
    f.set(SENTINEL);
    for args in [
        vec!["leader-role", "set", "--json", "--", ""],
        vec!["leader-role", "append", "--json", "--", "one", "two"],
        vec!["leader-role", "set", "--json", "--unknown"],
        vec!["leader-role", "show", "--json", "--json"],
    ] {
        let output = f.run(&args);
        assert!(!output.status.success());
        assert_eq!(json(&output)["reason"], "leader_prompt_invalid_input");
        assert!(!String::from_utf8_lossy(&output.stdout).contains(SENTINEL));
        assert_eq!(fs::read_to_string(f.path()).unwrap(), SENTINEL);
    }
    let missing = f.root.join("missing");
    let output = f.run(&[
        "leader-role",
        "set",
        "--json",
        "--file",
        missing.to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    assert_eq!(json(&output)["io_kind"], "NotFound");
    assert_eq!(json(&output)["config_path"], f.path().to_str().unwrap());
    assert_eq!(json(&output)["io_path"], missing.to_str().unwrap());
    let input = f.root.join("bad-utf8");
    fs::write(&input, [0xff]).unwrap();
    assert!(!f
        .run(&["leader-role", "set", "--file", input.to_str().unwrap()])
        .status
        .success());
    fs::write(&input, b"nul\0bytes").unwrap();
    assert!(!f
        .run(&["leader-role", "append", "--file", input.to_str().unwrap()])
        .status
        .success());
    assert_eq!(fs::read_to_string(f.path()).unwrap(), SENTINEL);
    fs::write(f.path(), [0xff]).unwrap();
    assert_eq!(
        json(&f.run(&["leader-role", "append", "--json", "--", "new"]))["reason"],
        "leader_prompt_unreadable"
    );
    assert_eq!(fs::read(f.path()).unwrap(), [0xff]);
    f.set(SENTINEL); // set repairs corrupt text without first decoding it.
    fs::write(f.path(), [0xff]).unwrap();
    assert!(f.run(&["leader-role", "clear"]).status.success());
}
#[test]
fn leader_prompt_multiple_cli_appends_serialize_without_lost_updates() {
    if !in_isolated_case("leader_prompt_multiple_cli_appends_serialize_without_lost_updates") {
        return;
    }
    let f = Fixture::new();
    let mut children = Vec::new();
    for id in 0..8 {
        children.push(
            f.command(&[
                "leader-role",
                "append",
                "--json",
                "--",
                &format!("entry-{id}"),
            ])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap(),
        );
    }
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    let body = fs::read_to_string(f.path()).unwrap();
    let actual: std::collections::BTreeSet<String> =
        body.split("\n\n").map(str::to_string).collect();
    assert_eq!(actual, (0..8).map(|id| format!("entry-{id}")).collect());
    assert_eq!(body.split("\n\n").count(), 8);
}
#[test]
fn leader_prompt_management_requires_home_and_never_uses_workspace_fallback() {
    if !in_isolated_case("leader_prompt_management_requires_home_and_never_uses_workspace_fallback")
    {
        return;
    }
    let f = Fixture::new();
    let absent_home = f.root.join("missing-home");
    let output = f
        .command(&["leader-role", "set", "--json", "--", "text"])
        .env("HOME", &absent_home)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(json(&output)["reason"], "leader_prompt_write_failed");
    assert_eq!(json(&output)["io_kind"], "NotFound");
    assert_eq!(
        json(&output)["config_path"],
        absent_home
            .join(".team-agent/leader-prompt.txt")
            .to_str()
            .unwrap()
    );
    assert_eq!(
        json(&output)["io_path"],
        absent_home.join(".team-agent").to_str().unwrap()
    );
    assert!(!absent_home.exists());
    for home in ["", "relative"] {
        let output = f
            .command(&["leader-role", "show", "--json"])
            .env("HOME", home)
            .output()
            .unwrap();
        #[cfg(not(windows))]
        assert_eq!(json(&output)["reason"], "leader_prompt_home_unavailable");
        assert!(!f.cwd.join(".team").exists());
    }
}

#[cfg(unix)]
#[test]
fn leader_prompt_permission_failures_are_typed_and_preserve_old_body() {
    if !in_isolated_case("leader_prompt_permission_failures_are_typed_and_preserve_old_body") {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    let f = Fixture::new();
    f.set(SENTINEL);
    // Root builders use an unprivileged child, not a permission-test skip.
    let cli = f.root.join("team-agent");
    fs::copy(env!("CARGO_BIN_EXE_team-agent"), &cli).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    for path in [&f.root, &f.home, &f.cwd] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let run = |args: &[&str]| {
        let mut command = Command::new(&cli);
        command
            .args(args)
            .current_dir(&f.cwd)
            .env("HOME", &f.home)
            .env_remove("USERPROFILE");
        for key in hermetic::CALLER_IDENTITY_ENVS {
            command.env_remove(key);
        }
        if unsafe { libc::geteuid() } == 0 {
            command.gid(65534).uid(65534);
        }
        command.output().unwrap()
    };
    fs::set_permissions(
        f.path().parent().unwrap(),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fs::set_permissions(f.path(), fs::Permissions::from_mode(0o000)).unwrap();
    let output = run(&["leader-role", "show", "--json"]);
    assert!(!output.status.success());
    assert_eq!(json(&output)["reason"], "leader_prompt_unreadable");
    assert_eq!(json(&output)["io_kind"], "PermissionDenied");
    fs::set_permissions(f.path(), fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(
        f.path().parent().unwrap(),
        fs::Permissions::from_mode(0o555),
    )
    .unwrap();
    let output = run(&["leader-role", "set", "--json", "--", "new text"]);
    assert!(!output.status.success());
    assert_eq!(json(&output)["reason"], "leader_prompt_write_failed");
    assert_eq!(json(&output)["io_kind"], "PermissionDenied");
    assert_eq!(fs::read_to_string(f.path()).unwrap(), SENTINEL);
    assert!(!String::from_utf8_lossy(&output.stdout).contains(SENTINEL));
    fs::set_permissions(
        f.path().parent().unwrap(),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
}

#[cfg(unix)]
fn native_canaries(f: &Fixture) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = f.root.join("native-canaries");
    fs::create_dir(&bin).unwrap();
    for name in ["pi", "codex", "claude", "grok", "agy", "copilot", "tmux"] {
        let path = bin.join(name);
        let log = f.root.join(format!("{name}-executed"));
        // A missing session is a real preflight result, not a synthetic caller tuple.
        let script = if name == "tmux" {
            "#!/bin/sh\nif [ \"$1\" = -V ]; then printf 'tmux 3.3\\n'; exit 0; fi\nexit 1\n"
                .to_string()
        } else {
            format!(
                "#!/bin/sh\nprintf executed >> '{}'\nexit 77\n",
                log.display()
            )
        };
        fs::write(&path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}
#[cfg(unix)]
#[test]
fn leader_prompt_unreadable_and_unsupported_leaders_fail_before_native_spawn_or_state() {
    if !in_isolated_case(
        "leader_prompt_unreadable_and_unsupported_leaders_fail_before_native_spawn_or_state",
    ) {
        return;
    }
    for provider in ["pi", "claude", "codex", "grok", "agy", "copilot"] {
        let f = Fixture::new();
        f.set(SENTINEL);
        let bin = native_canaries(&f);
        fs::write(f.path(), [0xff]).unwrap();
        let output = f
            .command(&[provider, "--external-leader", "--json"])
            .env("PATH", &bin)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{provider}: {:?}", output);
        assert_eq!(
            json(&output)["reason"],
            "leader_prompt_unreadable",
            "{provider}: {:?}",
            output
        );
        assert_eq!(json(&output)["io_kind"], "InvalidData");
        assert_eq!(json(&output)["config_path"], f.path().to_str().unwrap());
        assert!(!String::from_utf8_lossy(&output.stdout).contains(SENTINEL));
        assert!(!f.cwd.join(".team").exists());
        for name in ["pi", "claude", "codex", "grok", "agy", "copilot"] {
            assert!(!f.root.join(format!("{name}-executed")).exists());
        }
    }
    {
        let provider = "copilot";
        let f = Fixture::new();
        f.set(SENTINEL);
        let bin = native_canaries(&f);
        let output = f
            .command(&[provider, "--external-leader", "--json"])
            .env("PATH", &bin)
            .output()
            .unwrap();
        assert_eq!(json(&output)["reason"], "leader_prompt_unsupported");
        assert_eq!(
            json(&output)["action"],
            "Use pi, claude, codex, grok or agy, or run team-agent leader-role clear"
        );
        assert!(!output.status.success());
        assert!(!f.cwd.join(".cursor").exists());
        assert!(!f.cwd.join(".team").exists());
        assert!(!f.home.join(".team-agent/runtime/leader-prompts").exists());
    }
}
#[cfg(unix)]
#[test]
fn leader_prompt_native_slot_conflicts_are_typed_without_partial_team_state() {
    if !in_isolated_case("leader_prompt_native_slot_conflicts_are_typed_without_partial_team_state")
    {
        return;
    }
    for args in [
        vec![
            "codex",
            "--external-leader",
            "--json",
            "--",
            "-c",
            "developer_instructions='unparsed'",
        ],
        vec![
            "claude",
            "--external-leader",
            "--json",
            "--",
            "--append-system-prompt",
            "one",
            "--append-system-prompt=two",
        ],
        vec![
            "grok",
            "--external-leader",
            "--json",
            "--",
            "--rules",
            "one",
            "--rules",
            "two",
        ],
        // Agy carries the stored text in its own agent file: a user `--agent` or
        // `--settings` would replace the owned agent or its trust settings.
        vec!["agy", "--external-leader", "--json", "--", "--agent", "mine"],
        vec!["agy", "--external-leader", "--json", "--", "--settings", "{}"],
        vec!["agy", "--external-leader", "--json", "--", "--settings={}"],
    ] {
        let f = Fixture::new();
        f.set(SENTINEL);
        let bin = native_canaries(&f);
        let output = f.command(&args).env("PATH", &bin).output().unwrap();
        assert_eq!(
            json(&output)["reason"],
            "leader_prompt_conflict",
            "{:?}",
            output
        );
        assert_eq!(json(&output)["action"], "Move the supplemental text into team-agent leader-role and remove conflicting native arguments");
        assert!(!output.status.success());
        assert!(!f.cwd.join(".team").exists());
        assert!(!String::from_utf8_lossy(&output.stdout).contains(SENTINEL));
    }
}
