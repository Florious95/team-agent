//! M68 · backend:providers/every-provider-accepts-native-launch-arguments-except-the-managed-ones
//! through the public command, with the agy agent and machine-route rules that build on it.
//!
//! First half: `--dry-run` plans, which start nothing. Second half: real starts of scripted
//! programs on private tmux servers with an isolated HOME. No model, network or credential.
//! Not started for real here: claude, gemini_cli, grok, cursor, kiro, claude_tui, pi, pi_tui and
//! codex_app_server; their placement is covered by plans only.
#![cfg(target_os = "macos")]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
#[path = "e2e/framework.rs"]
pub mod framework;
#[path = "support/provider_stub.rs"]
mod provider_stub;
#[path = "support/temp_workspace.rs"]
mod temp_workspace;

use framework::{pid_is_running, run_ta_env, ta_binary, wait_for_or_panic, TaResult, TestWorkspace};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt, path::{Path, PathBuf}, process::Command, time::Duration};
use temp_workspace::TempWorkspace;

/// Unknown to Team Agent: passed in this order, unsplit, unexpanded and with its repeat.
const EXTRA: [&str; 5] = ["--m68-flag", "two words $HOME {workspace}", "--m68-switch", "--m68-flag", "b"];
const CANARY: &str = "PRIVATE_CANARY";
const CORE: &str = "---\nname: core\ndescription: Minimal main agent: core thinking only.\nexcludeDefaultComponents: true\nhooks: [../session/hooks.json]\ntools: [read_file, run_command, send_message]\n---\nCORE-BODY-MARKER\n";

const NON_PI: [&str; 14] = ["claude", "claude_code", "copilot", "gemini_cli", "agy", "codex", "grok", "cursor", "kiro", "claude_tui",
    "codex_app_server", "claude_stream", "grok_acp", "cursor_acp"];

// ---- plans

struct Desk { root: TempWorkspace }

/// Every file below a folder with its bytes.
fn tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = vec![];
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() { out.push((path.clone(), vec![])); out.extend(tree(&path)); } else { out.push((path.clone(), fs::read(&path).unwrap())); }
    }
    out.sort();
    out
}

impl Desk {
    fn new(tag: &str) -> Self {
        let root = TempWorkspace::new("m68", tag);
        for dir in ["work", "home"] { fs::create_dir(root.join(dir)).unwrap(); }
        Self { root }
    }
    // A structured preview probes the native PATH command even without extra arguments.
    fn with_probes(self) -> Self {
        let source = self.put("bin/probe.c", r#"
#include <stdio.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {
    if (argc != 2 || strcmp(argv[1], "--version")) return 1;
    const char *command = strrchr(argv[0], '/');
    command = command ? command + 1 : argv[0];
    if (!strcmp(command, "claude")) puts("2.1.353 (Claude Code)");
    else if (!strcmp(command, "grok")) puts(GROK);
    else { puts(CURSOR); usleep(100000); } /* Cursor discovery observes the running image. */
}
"#);
        let bin = self.root.join("bin");
        let image = bin.join("probe");
        let out = Command::new("cc").arg(format!("-DGROK={GROK:?}")).arg(format!("-DCURSOR={CURSOR:?}"))
            .arg("-o").arg(&image).arg(source).output().unwrap();
        assert!(out.status.success(), "fixture: {}", String::from_utf8_lossy(&out.stderr));
        for name in ["claude", "grok", "cursor-agent"] { fs::copy(&image, bin.join(name)).unwrap(); }
        self
    }
    fn work(&self) -> PathBuf { self.root.join("work") }
    fn put(&self, path: &str, text: &str) -> PathBuf {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }
    /// A plan and everything it printed. It never writes, whatever it answers.
    #[track_caller]
    fn ask(&self, args: &[&str]) -> (bool, Value, String) {
        let before = tree(&self.root);
        let out = Command::new(ta_binary()).env_clear().env("HOME", self.root.join("home")).env("PATH", format!("{}/bin:/usr/bin:/bin", self.root.display()))
            .env("TMPDIR", self.root.path()).env("TEAM_AGENT_TEST_TMP", self.root.path())
            .current_dir(self.work()).args(args).args(["--dry-run", "--json"]).output().unwrap();
        assert_eq!(tree(&self.root), before, "a preview wrote something: {args:?}");
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)).replace("\\\"", "\"");
        assert!(!text.contains(CANARY), "a value was printed: {text}");
        (out.status.success(), serde_json::from_slice(&out.stdout).unwrap_or(Value::Null), text)
    }
    #[track_caller]
    fn start(&self, provider: &str, args: &[&str]) -> (bool, Value, String) {
        let list = json!(args).to_string();
        let model = if matches!(provider, "pi" | "pi_tui") { "test/m1" } else { "m1" };
        self.ask(&["start", "echo", "--provider", provider, "--model", model, "--cli-args", &list])
    }
    #[track_caller]
    fn takes(&self, provider: &str, args: &[&str]) {
        let (ok, plan, text) = self.start(provider, args);
        assert!(ok, "{provider} takes {args:?}: {text}");
        assert_eq!(plan["steps"][0]["declaration"]["cli_args"], json!(args), "{provider}");
    }
    #[track_caller]
    fn refuses(&self, provider: &str, args: &[&str]) -> String {
        let (ok, _, text) = self.start(provider, args);
        assert!(!ok, "{provider} refuses {args:?}: {text}");
        assert!(text.contains("cli_args") || text.contains("cli-args"), "{provider} {args:?}: {text}");
        text
    }
}

#[test]
fn every_provider_takes_its_own_flags_word_for_word() {
    let desk = Desk::new("takes").with_probes();
    for provider in NON_PI {
        // Control: the same start without arguments is planned, and says nothing about them.
        let (ok, plan, text) = desk.ask(&["start", "echo", "--provider", provider, "--model", "m1"]);
        assert!(ok, "{provider} without arguments: {text}");
        assert!(plan["steps"][0]["declaration"].get("cli_args").is_none_or(|v| v.is_null() || *v == json!([])), "{plan}");
        desk.takes(provider, &EXTRA);
        desk.takes(provider, &["-Z", "bare"]);
    }
    for provider in ["pi", "pi_tui"] { desk.takes(provider, &EXTRA); }
}

#[test]
fn every_spelling_of_a_named_start_takes_the_list_in_either_order() {
    let desk = Desk::new("verbs");
    let list = json!(EXTRA).to_string();
    let joined = format!("--cli-args={list}");
    for verb in ["start", "agent start", "agent add", "start-agent", "add-agent"] {
        for tail in [vec!["--provider", "codex", "--model", "m1", "--cli-args", &list], vec![&joined, "--model", "m1", "--provider", "codex"]] {
            let args: Vec<&str> = verb.split(' ').chain(["echo"]).chain(tail).collect();
            let (ok, plan, text) = desk.ask(&args);
            assert!(ok, "{args:?}: {text}");
            assert_eq!(plan["steps"][0]["declaration"]["cli_args"], json!(EXTRA), "{args:?}");
        }
    }
}

#[test]
fn only_a_named_start_takes_the_list() {
    let desk = Desk::new("scope");
    for args in [&["start", "--cli-args", "[]"][..], &["restart", "--cli-args", "[]"], &["restart", "echo", "--cli-args", "[]"],
        &["start", "echo", "--provider", "codex", "--model", "m1", "--cli-args", "[]", "--cli-args", "[]"]] {
        let (ok, _, text) = desk.ask(args);
        assert!(!ok, "{args:?}: {text}");
    }
    let (ok, _, text) = desk.start("fake", &["--x"]);
    assert!(!ok && text.contains("cli_args is not supported for provider fake"), "{text}");
}

#[test]
fn a_list_that_cannot_be_arguments_is_refused() {
    let desk = Desk::new("shape");
    for provider in NON_PI {
        for bad in [&["message"][..], &["--"], &["--m68-flag", "--"], &["--m68-flag", "a\0b"]] { desk.refuses(provider, bad); }
    }
    for raw in ["null", "{}", "\"--x\"", "[1]", "[\"--x\",]", "[\"--x\"", "[[\"--x\"]]"] {
        let (ok, _, text) = desk.ask(&["start", "echo", "--provider", "codex", "--model", "m1", "--cli-args", raw]);
        assert!(!ok && text.replace('-', "_").contains("cli_args"), "{raw}: {text}");
    }
}

/// (providers, flags answered by `--model`, by `--effort`, by `--bypass true`, removed, only checked as refused)
type Managed = (&'static [&'static str], &'static [&'static str], &'static [&'static str], &'static [&'static str], &'static [&'static str], &'static [&'static str]);
const MANAGED: &[Managed] = &[
    (&["agy"], &["--model"], &[], &["--dangerously-skip-permissions"],
     &["--settings", "--conversation", "--resume", "--continue", "--print", "--prompt", "--prompt-interactive", "--input-format", "--output-format",
       "--json-schema", "--remote-agent", "--project", "--new-project"], &["-r", "-c", "-p", "-i"]),
    (&["codex", "codex_app_server"], &["--model"], &[], &["--dangerously-bypass-approvals-and-sandbox"],
     &["--no-alt-screen", "--no-daemon", "--cd", "--worktree", "--remote", "--cloud", "--last"], &["-m", "-s", "--sandbox", "-C"]),
    (&["codex_app_server"], &[], &[], &[], &["--listen", "--stdio", "--print-startup-config", "--ws-auth", "--ws-token-file"], &[]),
    (&["claude", "claude_code", "claude_tui", "claude_stream"], &["--model"], &["--effort"], &["--dangerously-skip-permissions"],
     &["--append-system-prompt", "--mcp-config", "--session-id", "--resume", "--continue", "--fork-session", "--name", "--print", "--input-format",
       "--output-format", "--worktree", "--tmux", "--bg", "--cloud", "--teleport", "--from-pr"], &["-r", "-c", "-n", "-p", "-w", "--permission-mode"]),
    (&["claude_tui", "claude_stream"], &[], &[], &[], &["--allowedTools", "--allowed-tools"], &[]),
    (&["claude_stream"], &[], &[], &[], &["--verbose", "--replay-user-messages", "--permission-prompt-tool"], &[]),
    (&["grok"], &["--model"], &["--effort"], &["--always-approve"],
     &["--cwd", "--leader-socket", "--rules", "--resume", "--session-id", "--continue", "--fork", "--fork-session", "--single", "--prompt-file",
       "--output-format", "--worktree"], &["-m", "--reasoning-effort", "-r", "-s", "-c", "-p", "-w", "--permission-mode"]),
    (&["grok_acp"], &["--model"], &["--effort"], &["--always-approve"], &["--no-leader", "--leader", "--leader-socket", "--allow"],
     &["-m", "--reasoning-effort", "--permission-mode"]),
    (&["cursor", "cursor_acp"], &["--model"], &[], &["--force"],
     &["--workspace", "--approve-mcps", "--trust", "--resume", "--continue", "--print", "--output-format", "--api-key", "--worktree"],
     &["-f", "--yolo", "-p", "-w"]),
    (&["kiro"], &["--model"], &["--effort"], &["--trust-all-tools"], &["--require-mcp-startup", "--resume", "--resume-id"], &[]),
    (&["copilot"], &["--model"], &[], &["--allow-all"],
     &["--no-color", "--no-auto-update", "--no-remote", "--disable-builtin-mcps", "--additional-mcp-config", "--session-id", "--resume", "--continue",
       "--name", "--prompt", "--interactive", "--acp"], &["-r", "-n", "-p", "-i", "-C", "--allow-all-tools", "--yolo"]),
    (&["gemini_cli"], &["--model"], &[], &["--yolo"], &["--prompt", "--prompt-interactive", "--resume"],
     &["-m", "-p", "-i", "-r", "-y", "--approval-mode"]),
];

#[test]
fn a_flag_team_agent_manages_is_refused_in_every_spelling() {
    let desk = Desk::new("managed");
    let mut wrong = vec![];
    for (providers, model, effort, bypass, remove, loose) in MANAGED {
        for provider in *providers {
            for (flags, fix) in [(model, Some("use --model")), (effort, Some("use --effort")), (bypass, Some("use --bypass true")),
                (remove, Some("remove it")), (loose, None)] {
                for flag in *flags {
                    let glued = if flag.starts_with("--") { format!("{flag}={CANARY}") } else { format!("{flag}{CANARY}") };
                    for args in [vec![*flag, CANARY], vec![glued.as_str()]] {
                        let (ok, _, text) = desk.start(provider, &args);
                        let said = text.contains("cli_args[0]") && text.contains("is managed by Team Agent for provider")
                            && fix.is_none_or(|fix| text.contains(&format!("cli_args[0]: {flag} is managed by Team Agent for provider "))
                                && text.contains(fix));
                        if ok || !said { wrong.push(format!("{provider} {}: ok={ok} {text}", args[0].split('=').next().unwrap())); }
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} managed spellings are not refused as such:\n{}", wrong.len(), wrong[..wrong.len().min(20)].join("\n"));
    // The index counts from the start of the list, wherever the flag stands.
    let text = desk.refuses("agy", &["--m68-flag", "a", "--model", CANARY]);
    assert!(text.contains("cli_args[2]: --model is managed by Team Agent for provider agy; use --model"), "{text}");
    let text = desk.refuses("kiro", &["--agent", "mine"]);
    assert!(text.contains("Kiro runs Team Agent's own agent file and a merged one cannot be verified; remove it"), "{text}");
}

#[test]
fn codex_settings_are_managed_by_key() {
    let desk = Desk::new("codex");
    let managed = [("model", "model"), ("model_reasoning_effort", "model_reasoning_effort"), ("developer_instructions", "developer_instructions"),
        ("mcp_servers.team_orchestrator", "mcp_servers"), ("mcp_servers.team_orchestrator.command", "mcp_servers"),
        ("mcp_servers.\"team_orchestrator\".args", "mcp_servers"), ("mcp_servers", "mcp_servers"), (" mcp_servers . team_orchestrator ", "mcp_servers"),
        ("check_for_update_on_startup", "check_for_update_on_startup"), ("tui.status_line", "tui"), ("tui", "tui"), ("tui.resume_cwd", "tui"),
        ("shell_environment_policy.inherit", "shell_environment_policy"), ("shell_environment_policy", "shell_environment_policy"),
        ("projects", "projects"), ("projects.\"/tmp/x\".trust_level", "projects"), ("approval_policy", "approval_policy"), ("sandbox_mode", "sandbox_mode")];
    for provider in ["codex", "codex_app_server"] {
        for (key, named) in managed {
            let pair = format!("{key}={CANARY}");
            let (long, short) = (format!("--config={pair}"), format!("-c{pair}"));
            for args in [vec!["-c", &pair], vec!["--config", &pair], vec![&long], vec![&short]] {
                let text = desk.refuses(provider, &args);
                assert!(text.contains("cli_args[") && text.contains(named), "{provider} {key}: {text}");
            }
        }
        desk.refuses(provider, &["-c", "tui.theme"]);
        desk.refuses(provider, &["-c"]);
        for pair in ["tui.theme=dark", "mcp_servers.mine.command=x", "model_provider=x", "shell_environment_policy.exclude=[]", "features.x=true", "a=b=c"] {
            desk.takes(provider, &["-c", pair]);
            desk.takes(provider, &[&format!("--config={pair}")]);
        }
        desk.takes(provider, &["--search", "--add-dir", "/tmp/a", "--add-dir", "/tmp/b"]);
    }
}

#[test]
fn flags_that_only_look_managed_are_passed() {
    let desk = Desk::new("near").with_probes();
    for provider in ["claude", "claude_code", "claude_tui", "claude_stream"] {
        desk.takes(provider, &["--agent", "mine", "--agents", "{}", "--add-dir", "a", "--add-dir", "b", "--settings", "x.json"]);
    }
    desk.takes("claude", &["--verbose", "--allowedTools", "Read"]);
    desk.takes("copilot", &["--mode", "plan", "--allow-tool", "a", "--allow-tool", "b"]);
    desk.takes("agy", &["--mode", "rpc", "--effort", "high", "--add-dir", "a", "--add-dir", "b"]);
    desk.takes("codex", &["--models", "x", "--full-auto"]);
    desk.takes("grok", &["--modeling", "--allow", "x"]);
    desk.takes("gemini_cli", &["--modelish"]);
}

#[test]
fn pi_keeps_its_closed_table_and_passes_what_is_not_in_it() {
    let desk = Desk::new("pi");
    for provider in ["pi", "pi_tui"] {
        for args in [&["--verbose"][..], &["--no-context-files"], &["--skill", "a b"], &["--plan"], &["--offline", "--verbose", "--no-skills"],
            &["--use-theme", "dark", "--tui-mode", "regular"]] { desk.takes(provider, args); }
        for flag in ["--model", "--thinking", "--provider", "--api-key", "--append-system-prompt", "--system-prompt", "--session", "--session-id",
            "--session-dir", "--no-session", "--continue", "-c", "--resume", "-r", "--fork", "--agent-dir", "--name", "-n", "--print", "-p", "--export",
            "--list-models", "--extension", "-e", "--no-extensions", "-ne", "--no-mcp", "--tools", "-t", "--exclude-tools", "-xt", "--no-tools", "-nt",
            "--no-builtin-tools", "-nbt"] {
            desk.refuses(provider, &[flag, CANARY]);
            if flag.starts_with("--") { desk.refuses(provider, &[&format!("{flag}={CANARY}")]); }
        }
        for bad in [&["--offline", "--offline"][..], &["--offline=1"], &["--offline", "text"], &["--use-theme"], &["--tui-mode", "other"], &["@file"],
            &["--"], &["text"], &["--mode", "json"], &["--mode=rpc"], &["--verbose", "a\nb"]] { desk.refuses(provider, bad); }
    }
    desk.takes("pi", &["--mode", "rpc"]);
    desk.refuses("pi_tui", &["--mode", "rpc"]);
    desk.refuses("pi_tui", &["--no-approve"]);
}

#[test]
fn an_agy_agent_is_looked_up_before_anything_is_written() {
    let desk = Desk::new("agy");
    let text = desk.refuses_agent(&["--agent", "core"]);
    assert!(text.contains(&format!("agy agent \"core\" not found in {}/.agents/agents or ~/.gemini/config/agents", desk.work().display())), "{text}");
    desk.put("home/.gemini/config/session/hooks.json", "{}");
    desk.put("home/.gemini/config/agents/core.md", CORE);
    desk.takes("agy", &["--agent", "core"]);
    desk.takes("agy", &["--m68-flag", "x", "--agent=core"]);
    for (bad, said) in [(&["--agent", "core", "--agent", "core"][..], "cli_args[2]: --agent may appear only once"),
        (&["--agent=core", "--agent=core"], "cli_args[1]: --agent may appear only once"),
        (&["--agent"], "agent"), (&["--agent", "../core"], "agent"), (&["--agent="], "agent")] {
        let text = desk.refuses_agent(bad);
        assert!(text.contains(said), "{bad:?}: {text}");
    }
    // The project's file comes first, so its missing hook is not papered over by the user's file.
    desk.put("work/.agents/agents/core.md", CORE);
    let text = desk.refuses_agent(&["--agent", "core"]);
    assert!(text.contains("core.md"), "{text}");
    desk.put("work/.agents/session/hooks.json", "{}");
    desk.takes("agy", &["--agent", "core"]);
}

impl Desk {
    #[track_caller]
    fn refuses_agent(&self, args: &[&str]) -> String {
        let (ok, _, text) = self.start("agy", args);
        assert!(!ok, "agy refuses {args:?}: {text}");
        text
    }
}

// ---- real starts

/// The agy and Codex terminal of M57, read from its source so the two cannot drift.
/// It also takes up the conversation it is asked to resume, as the real ones do.
fn terminal_source() -> String {
    let source = include_str!("m57_agy_codex_stop_e2e.rs").split("r##\"").nth(1).unwrap().split("\"##").next().unwrap();
    let start = "getpid());\n";
    assert_eq!(source.matches(start).count(), 1, "fixture: the conversation id's line");
    source.replace(start, "getpid());
    for (int i = 1; i < argc; i++) {
        char *id = strncmp(argv[i], \"--conversation=\", 15) ? argv[i] : argv[i] + 15;
        if (strlen(id) == 36 && id[8] == '-' && id[13] == '-' && id[18] == '-' && id[23] == '-') strcpy(session, id);
    }\n")
}
const HINT: &str = "Auto mode: edits & safe commands auto-approved (shift+tab to cycle)";
/// A native image in front of a scripted Python peer: it owns the pipes and is the provider process.
const LAUNCHER: &str = r#"
#include <signal.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>
static pid_t child;
static void forward(int s) { if (child > 0) kill(child, s); }
int main(int argc, char **argv) {
    char **a = calloc(argc + 3, sizeof *a);
    a[0] = "python3"; a[1] = "-I"; a[2] = PEER;
    for (int i = 1; i < argc; i++) a[i + 2] = argv[i];
    signal(SIGTERM, forward);
    if (!(child = fork())) { signal(SIGTERM, SIG_DFL); execvp(a[0], a); _exit(127); }
    int s;
    while (waitpid(child, &s, 0) < 0) {}
    return WIFEXITED(s) ? WEXITSTATUS(s) : 128 + WTERMSIG(s);
}
"#;
const CURSOR: &str = "2026.12.23-045d656";
const GROK: &str = "grok 2.0.25 (d45bc0d81417, public 1.0.116) [unified]";

/// (provider, public command, native image, model, words its launch line must still end with)
type Kind = (&'static str, &'static str, &'static str, &'static str, &'static [&'static str]);
const AGY: Kind = ("agy", "agy", "antigravity", "gemini-helium-high", &[]);
const CODEX: Kind = ("codex", "codex", "codex", "gpt-6.3-astra", &[]);
const COPILOT: Kind = ("copilot", "copilot", "copilot", "gpt-5.5", &[]);
const CLAUDE_STREAM: Kind = ("claude_stream", "claude", "claude", "m1", &[]);
const GROK_ACP: Kind = ("grok_acp", "grok", "grok", "m1", &["stdio"]);
const CURSOR_ACP: Kind = ("cursor_acp", "cursor-agent", "cursor-agent", "m1", &["acp"]);

struct Rig { ws: TestWorkspace, bin: PathBuf, path: String, kind: Kind }

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn cc(source: &Path, define: String, output: &Path) {
    let out = Command::new("cc").arg(define).arg("-o").arg(output).arg(source).output().unwrap();
    assert!(out.status.success(), "fixture: {}", String::from_utf8_lossy(&out.stderr));
}

impl Rig {
    /// A user's wrapper on PATH records every command line, then runs the scripted program.
    fn new(tag: &str, kind: Kind) -> Self {
        let ws = TestWorkspace::new(tag).with_owned_caller();
        let bin = ws.caller.as_ref().unwrap().root().join("m68-bin");
        fs::create_dir_all(bin.join("native")).unwrap();
        let (provider, command, image, model, _) = kind;
        let native = bin.join("native").join(image);
        let mut tail = format!("exec '{}' \"$@\"", native.display());
        match provider {
            "agy" | "codex" => {
                fs::write(bin.join("cli.c"), terminal_source()).unwrap();
                cc(&bin.join("cli.c"), format!("-DHINT={HINT:?}"), &native);
                fs::write(bin.join("native/exit_ms"), "0").unwrap();
            }
            "copilot" => tail = format!(
                "case \"$1\" in --version) echo 'copilot-test-target 1.0.0'; exit 0;; --list-models) echo {model}; exit 0;; esac\n[ -n \"$TMUX_PANE\" ] || exit 0\nseat=$(tmux display-message -p -t \"$TMUX_PANE\" '#{{window_name}}')\n[ -t 1 ] && {}\nexec -a copilot '{}' fake-worker --workspace \"$PWD\" --agent-id \"$seat\"",
                provider_stub::copilot_ready_printf(), ta_binary().display()),
            _ => {
                let peer = if provider == "claude_stream" { "fake_claude_stream.py" } else { "fake_acp.py" };
                fs::write(bin.join("fake_acp.py"), include_str!("fixtures/m52/fake_acp.py")).unwrap();
                fs::write(bin.join("fake_claude_stream.py"), include_str!("fixtures/m52/fake_claude_stream.py")).unwrap();
                let version = if provider == "cursor_acp" { CURSOR } else { GROK };
                fs::write(bin.join("acp.json"), json!({"version": version}).to_string()).unwrap();
                fs::write(bin.join("cli.c"), LAUNCHER).unwrap();
                cc(&bin.join("cli.c"), format!("-DPEER={:?}", bin.join(peer)), &native);
                if provider == "cursor_acp" {
                    // Installed like the vendor's: a version folder whose launcher runs its bundled node.
                    let install = bin.join("versions").join(CURSOR);
                    fs::create_dir_all(&install).unwrap();
                    fs::rename(&native, install.join("node")).unwrap();
                    fs::write(install.join("index.js"), "").unwrap();
                    executable(&install.join(command), "#!/bin/bash\nself=\"$0\"\nwhile [ -L \"$self\" ]; do self=\"$(readlink \"$self\")\"; done\nhere=\"$(cd \"$(dirname \"$self\")\" && pwd)\"\nexec -a \"$0\" \"$here/node\" \"$here/index.js\" \"$@\"\n");
                    std::os::unix::fs::symlink(install.join(command), &native).unwrap();
                }
            }
        }
        fs::create_dir(bin.join("wrapper")).unwrap();
        executable(&bin.join("wrapper").join(command), &format!(
            "#!/bin/bash\n{{ for a in \"$@\"; do printf '%s\\0' \"$a\"; done; printf '\\1'; }} >> '{}'\n{tail}\n", bin.join("argv").display()));
        // No other program of that name is reachable.
        let ambient = std::env::var_os("PATH").unwrap();
        let rest = std::env::split_paths(&ambient).filter(|dir| !dir.join(command).exists());
        let path = std::env::join_paths([bin.join("wrapper"), bin.join("native")].into_iter().chain(rest)).unwrap().into_string().unwrap();
        Self { ws, bin, path, kind }
    }

    fn home(&self) -> PathBuf { self.ws.caller.as_ref().unwrap().home().to_path_buf() }

    fn run(&self, args: &[&str]) -> TaResult {
        let out = run_ta_env(&self.ws, args, &[("PATH", &self.path)]);
        if self.ws.state_json_path().exists() {
            if let Some(socket) = self.ws.read_state()["tmux_socket"].as_str().map(Path::new).filter(|path| path.exists()) {
                self.ws.register_owned_tmux_socket(socket);
            }
        }
        out
    }

    /// `start worker` with these native arguments, or without the option at all.
    fn try_start(&self, args: Option<&[&str]>) -> TaResult { self.launch(args, false) }

    fn launch(&self, args: Option<&[&str]>, stopped: bool) -> TaResult {
        let list = json!(args).to_string();
        let mut line = vec!["start", "worker", "--provider", self.kind.0, "--model", self.kind.3, "--role", "M68-ROLE-DUTY", "--json"];
        if args.is_some() { line.extend(["--cli-args", &list]); }
        // The scripted Copilot has no conversation to go back to.
        if stopped && self.kind.0 == "copilot" { line.extend(["--session", "fresh"]); }
        self.run(&line)
    }

    /// Stop the seat and start it again.
    #[track_caller]
    fn again(&self, args: Option<&[&str]>) -> Value {
        self.stop();
        let out = self.launch(args, true);
        assert!(out.is_success(), "{} start again {args:?}: {}{}", self.kind.0, out.stdout, out.stderr);
        out.json()
    }

    #[track_caller]
    fn start(&self, args: Option<&[&str]>) -> Value {
        let out = self.try_start(args);
        assert!(out.is_success(), "{} start {args:?}: {}{}", self.kind.0, out.stdout, out.stderr);
        out.json()
    }

    #[track_caller]
    fn stop(&self) {
        let out = self.run(&["stop", "worker", "--json"]);
        assert!(out.is_success(), "{} stop: {}{}", self.kind.0, out.stdout, out.stderr);
    }

    fn seat(&self) -> Value {
        let state = self.ws.read_state();
        ["/agents/worker", "/teams/current/agents/worker"].iter().find_map(|at| state.pointer(at)).unwrap_or_else(|| panic!("no seat: {state}")).clone()
    }

    fn pid(&self) -> u32 { self.seat()["pane_pid"].as_u64().expect("the seat's process") as u32 }

    /// Every recorded command line, version and catalog questions included.
    fn lines(&self) -> Vec<Vec<String>> {
        let text = fs::read_to_string(self.bin.join("argv")).unwrap_or_default();
        text.split_terminator('\u{1}').map(|line| line.split_terminator('\0').map(String::from).collect()).collect()
    }

    /// The seat's own launches.
    fn launches(&self) -> Vec<Vec<String>> {
        let own = |line: &Vec<String>| line.iter().any(|a| matches!(a.as_str(), "--add-dir" | "-c" | "--session-id" | "--resume" | "stdio" | "acp"))
            || self.kind.0 == "copilot" && line.iter().any(|a| a == "--model");
        self.lines().into_iter().filter(own).collect()
    }

    /// The `count`th launch has `args` once, after everything of ours; probes never have them.
    #[track_caller]
    fn assert_launch(&self, count: usize, args: &[&str]) -> Vec<String> {
        wait_for_or_panic(&format!("launch {count}"), || self.launches().len() >= count, Duration::from_secs(20));
        let launches = self.launches();
        assert_eq!(launches.len(), count, "{launches:?}");
        let line = launches[count - 1].clone();
        let expected: Vec<String> = args.iter().chain(self.kind.4).map(|a| (*a).to_owned()).collect();
        assert!(line.ends_with(&expected), "{} launch {count} ends with {expected:?}: {line:?}", self.kind.0);
        for flag in ["--m68-flag", "--m68-switch"] {
            let asked = args.iter().filter(|a| **a == flag).count();
            assert_eq!(line.iter().filter(|a| *a == flag).count(), asked, "{flag} in {line:?}");
        }
        for probe in self.lines().iter().filter(|line| !launches.contains(line)) {
            assert!(!probe.iter().any(|a| a.starts_with("--m68")), "a probe got the seat's arguments: {probe:?}");
        }
        line
    }

    #[track_caller]
    fn send(&self, text: &str) {
        let out = self.run(&["send", "worker", text, "--detail", "--json"]);
        assert!(out.is_success(), "{} send: {}{}", self.kind.0, out.stdout, out.stderr);
        let seen = || ["native/submitted", "acp.log", "claude.log"].iter()
            .map(|name| fs::read_to_string(self.bin.join(name)).unwrap_or_default().lines().filter(|l| l.contains(text)
                && (!l.starts_with('{') || l.contains("\"in\""))).count()).sum::<usize>();
        // The scripted Copilot keeps no record, and the scripted Codex never loads its team tools, so
        // its mail is only stored.
        if !matches!(self.kind.0, "copilot" | "codex") {
            let until = std::time::Instant::now() + Duration::from_secs(15);
            while seen() == 0 && std::time::Instant::now() < until { std::thread::sleep(Duration::from_millis(100)); }
            assert_eq!(seen(), 1, "{} got it once: {}", self.kind.0, out.stdout);
        }
    }

    fn role_file(&self) -> String {
        let files: Vec<_> = tree(&self.ws.path().join(".team")).into_iter().filter(|(path, _)| path.ends_with("agents/worker.md")).collect();
        assert_eq!(files.len(), 1, "one role file: {:?}", files.iter().map(|(path, _)| path).collect::<Vec<_>>());
        String::from_utf8(files[0].1.clone()).unwrap()
    }
}

/// Start, mail, repeat, change, stop, resume and clear, with one list of arguments throughout.
#[track_caller]
fn journey(tag: &str, kind: Kind, args: &[&str]) {
    let rig = Rig::new(tag, kind);
    let given = (!args.is_empty()).then_some(args);
    rig.start(given);
    rig.assert_launch(1, args);
    assert!(!rig.ws.read_state().to_string().contains("pi_rpc_transport"), "never a Pi RPC seat");
    assert_eq!(rig.role_file().contains("cli_args"), !args.is_empty(), "{}", rig.role_file());
    rig.send("m68 first mail");
    let pid = rig.pid();
    // The same declaration again is nothing to do; another one needs a stop first.
    rig.start(given);
    let changed = rig.try_start(Some(&["--m68-other"]));
    assert!(!changed.is_success(), "a running seat took other arguments: {}{}", changed.stdout, changed.stderr);
    assert!(pid_is_running(pid) && rig.pid() == pid, "the running seat is left alone");
    rig.assert_launch(1, args);
    assert!(!rig.role_file().contains("--m68-other"), "{}", rig.role_file());
    // Leaving the option out keeps the saved list.
    rig.again(None);
    rig.assert_launch(2, args);
    if args.is_empty() { return; }
    rig.again(Some(&[]));
    let line = rig.assert_launch(3, &[]);
    assert!(!line.iter().any(|a| a.starts_with("--m68")), "{line:?}");
    assert!(!rig.role_file().contains("cli_args"), "{}", rig.role_file());
}

#[test]
fn control_agy_without_arguments() { journey("m68-agy0", AGY, &[]); }
#[test]
fn control_codex_without_arguments() { journey("m68-cdx0", CODEX, &[]); }
#[test]
fn control_copilot_without_arguments() { journey("m68-cop0", COPILOT, &[]); }
#[test]
fn control_claude_stream_without_arguments() { journey("m68-cls0", CLAUDE_STREAM, &[]); }
#[test]
fn control_grok_acp_without_arguments() { journey("m68-gac0", GROK_ACP, &[]); }
#[test]
fn control_cursor_acp_without_arguments() { journey("m68-cac0", CURSOR_ACP, &[]); }

#[test]
fn an_agy_seat_keeps_its_arguments_for_life() { journey("m68-agy1", AGY, &EXTRA); }
#[test]
fn a_codex_seat_keeps_its_arguments_for_life() { journey("m68-cdx1", CODEX, &EXTRA); }
/// `--mode` is Copilot's own flag here, not the one that turns Pi into a pipe.
#[test]
fn a_copilot_seat_keeps_its_arguments_for_life() { journey("m68-cop1", COPILOT, &["--mode", "plan", "--m68-flag", "two words {workspace}"]); }
#[test]
fn a_claude_stream_seat_keeps_its_arguments_for_life() { journey("m68-cls1", CLAUDE_STREAM, &EXTRA); }
#[test]
fn a_grok_acp_seat_keeps_its_arguments_for_life() { journey("m68-gac1", GROK_ACP, &EXTRA); }
#[test]
fn a_cursor_acp_seat_keeps_its_arguments_for_life() { journey("m68-cac1", CURSOR_ACP, &EXTRA); }

#[test]
fn a_flag_the_program_does_not_know_is_a_failed_start_with_its_own_words() {
    let rig = Rig::new("m68-unknown", CLAUDE_STREAM);
    fs::write(rig.bin.join("claude.json"), json!({"unsupported": "--m68-flag"}).to_string()).unwrap();
    let out = rig.try_start(Some(&["--m68-flag", "x"]));
    let text = format!("{}{}", out.stdout, out.stderr);
    assert!(!out.is_success() && text.contains("unknown option '--m68-flag'"), "{text}");
    assert!(!text.contains("NeedsRecovery") && !text.contains("refused_launch_still_active"), "{text}");
    assert_eq!(rig.launches().len(), 1, "one refused worker launch");
    assert_eq!(rig.launches().iter().filter(|line| !line.iter().any(|a| a == "--m68-flag")).count(), 0, "never retried without it");
}

/// The request that started this work: `team-agent start` an agy teammate with `--agent core`.
#[test]
fn an_agy_teammate_runs_the_users_agent_and_stays_on_the_team() {
    let rig = Rig::new("m68-core", AGY);
    let agents = rig.ws.path().join(".agents");
    fs::create_dir_all(agents.join("agents")).unwrap();
    fs::create_dir_all(agents.join("session")).unwrap();
    fs::write(agents.join("session/hooks.json"), "{}").unwrap();
    fs::write(agents.join("agents/core.md"), CORE).unwrap();
    let args = ["--agent", "core", "--m68-flag", "x"];
    rig.start(Some(&args));
    let check = |count: usize| {
        let line = rig.assert_launch(count, &["--m68-flag", "x"]);
        let named: Vec<&String> = line.iter().filter(|a| a.starts_with("--agent")).collect();
        assert_eq!(named, ["--agent"], "{line:?}");
        let owned = &line[line.iter().position(|a| a == "--agent").unwrap() + 1];
        assert!(owned.starts_with("team-") && !line.iter().any(|a| a == "core"), "{line:?}");
        let folder = &line[line.iter().position(|a| a == "--add-dir").unwrap() + 1];
        let text = fs::read_to_string(Path::new(folder).join(format!(".agents/agents/{owned}.md"))).unwrap();
        let order: Vec<usize> = ["excludeDefaultComponents: true", "Team messages use only the MCP server team-", "CORE-BODY-MARKER", "M68-ROLE-DUTY"]
            .iter().map(|part| text.find(part).unwrap_or_else(|| panic!("{part} not in {text}"))).collect();
        assert!(order.is_sorted(), "{order:?}: {text}");
        for part in ["tools: [read_file, run_command, send_message]", agents.join("session/hooks.json").to_str().unwrap(), &format!("name: {owned}")] {
            assert!(text.contains(part), "{part} not in {text}");
        }
        line
    };
    check(1);
    rig.send("m68 mail for core");
    rig.stop();
    // A missing agent refuses before the seat is launched; nothing falls back to the default one.
    fs::rename(agents.join("agents/core.md"), agents.join("core.away")).unwrap();
    let out = rig.try_start(None);
    assert!(!out.is_success(), "{}{}", out.stdout, out.stderr);
    assert_eq!(rig.launches().len(), 1);
    fs::rename(agents.join("core.away"), agents.join("agents/core.md")).unwrap();
    rig.start(None);
    let line = check(2);
    assert_eq!(line.iter().filter(|a| a.starts_with("--conversation=")).count(), 1, "resumed: {line:?}");
    assert_eq!(fs::read_to_string(agents.join("agents/core.md")).unwrap(), CORE);
}

/// All `route_ignored` lists anywhere in a receipt.
fn ignored(value: &Value, out: &mut Vec<Value>) {
    match value {
        Value::Object(map) => for (key, value) in map { if key == "route_ignored" { out.push(value.clone()); } else { ignored(value, out); } },
        Value::Array(list) => list.iter().for_each(|value| ignored(value, out)),
        _ => {}
    }
}

impl Rig {
    fn route(&self, key: &str, args: &[&str]) {
        let path = self.home().join(".team-agent/argv-routing.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, json!({"schema_version": 1, "enabled": true, "providers": {key: args}}).to_string()).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn pi_route_consumes_fork_id_and_optional_model_search() {
    let home = std::env::temp_dir().join(format!(
        "pi-route-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_micros()
    ));
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(home.join(".team-agent")).unwrap();
    // Put managed options first: any leaked value shows up as a stray positional in the receipt.
    let route = serde_json::json!({
        "schema_version": 1, "enabled": true,
        "providers": {"pi": ["--fork", "ID", "--list-models", "search", "--list-models", "--continue"]}
    });
    std::fs::write(home.join(".team-agent/argv-routing.json"), route.to_string()).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .env_clear()
        .env("HOME", &home)
        .current_dir(&home)
        .args(["start", "worker", "--dry-run", "--json", "--role", "Review"])
        .args(["--provider", "pi_tui", "--model", "demo/model"])
        .output()
        .unwrap();
    std::fs::remove_dir_all(home).unwrap();
    assert!(output.status.success(), "{output:?}");
    let receipt: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        receipt["steps"][0]["route_ignored"],
        serde_json::json!(["--fork", "--list-models", "--list-models", "--continue"])
    );
}

#[test]
fn a_machine_route_reaches_a_contract_seat_without_its_managed_flags() {
    let rig = Rig::new("m68-route", CODEX);
    rig.route("codex", &["stray", "--model", CANARY, "--m68-switch", "-c", "model=x", "--", "tail"]);
    let receipt = rig.start(Some(&["--m68-flag", "x"]));
    let line = rig.assert_routed(&["--m68-switch", "--m68-flag", "x"]);
    for gone in [CANARY, "stray", "tail", "model=x"] { assert!(!line.iter().any(|a| a == gone), "{gone}: {line:?}"); }
    let mut found = vec![];
    ignored(&receipt, &mut found);
    let names = found.first().unwrap_or_else(|| panic!("no route_ignored: {receipt}")).to_string();
    assert!(names.contains("--model") && names.contains("<positional>"), "{names}");
    assert!(!receipt.to_string().contains(CANARY), "{receipt}");
    assert!(!rig.role_file().contains("--m68-switch"), "a route is the machine's, not the role's: {}", rig.role_file());
}

#[test]
fn a_clean_route_is_not_reported_and_an_ignored_flag_is_named_to_people() {
    let rig = Rig::new("m68-human", CODEX);
    rig.route("codex", &["--m68-switch"]);
    let mut found = vec![];
    ignored(&rig.start(None), &mut found);
    assert_eq!(found, Vec::<Value>::new());
    rig.assert_routed(&["--m68-switch"]);
    rig.stop();
    rig.route("codex", &["--model", CANARY, "--m68-switch"]);
    let out = rig.run(&["start", "worker"]);
    let text = format!("{}{}", out.stdout, out.stderr);
    assert!(out.is_success() && text.contains("Route ignored for worker: --model"), "{text}");
    assert!(!text.contains(CANARY), "{text}");
}

#[test]
fn a_seats_own_agy_agent_wins_over_the_routes() {
    let rig = Rig::new("m68-both", AGY);
    let agents = rig.ws.path().join(".agents/agents");
    fs::create_dir_all(&agents).unwrap();
    for name in ["mine", "machine"] { fs::write(agents.join(format!("{name}.md")), format!("---\nname: {name}\n---\nBODY-OF-{name}\n")).unwrap(); }
    rig.route("agy", &["--agent", "machine", "--m68-switch"]);
    let body = |count: usize| {
        let line = rig.launches()[count - 1].clone();
        let after = |flag: &str| line[line.iter().position(|a| a == flag).unwrap() + 1].clone();
        fs::read_to_string(Path::new(&after("--add-dir")).join(format!(".agents/agents/{}.md", after("--agent")))).unwrap()
    };
    rig.start(None);
    rig.assert_routed(&["--m68-switch"]);
    assert!(body(1).contains("BODY-OF-machine"), "{}", body(1));
    let receipt = rig.again(Some(&["--agent", "mine"]));
    assert!(body(2).contains("BODY-OF-mine") && !body(2).contains("BODY-OF-machine"), "{}", body(2));
    let mut found = vec![];
    ignored(&receipt, &mut found);
    assert_eq!(found.first(), Some(&json!(["--agent"])), "{receipt}");
}

impl Rig {
    /// The latest launch ends with the route's flags, then the seat's.
    #[track_caller]
    fn assert_routed(&self, expected: &[&str]) -> Vec<String> {
        wait_for_or_panic("a launch", || !self.launches().is_empty(), Duration::from_secs(20));
        let line = self.launches().pop().unwrap();
        assert!(line.ends_with(&expected.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>()), "{expected:?} at the end of {line:?}");
        line
    }
}

/// What `agy` was started with by `team-agent agy`: its command line and the leader's agent file.
fn leader(tag: &str, args: &[&str]) -> (Vec<String>, String) {
    let rig = Rig::new(tag, AGY);
    // The leader's folder is the one its own pane is in.
    let caller = rig.ws.caller.as_ref().unwrap();
    let agents = caller.root().join(".agents/agents");
    fs::create_dir_all(&agents).unwrap();
    fs::write(agents.join("core.md"), "---\nname: core\ndescription: x\nmainAgent: true\ntools: [read_file]\n---\nCORE-BODY-MARKER\n").unwrap();
    // The launcher removes its folder afterwards, so the program itself keeps a copy.
    executable(&rig.bin.join("wrapper/agy"), &format!(
        "#!/bin/bash\n{{ for a in \"$@\"; do printf '%s\\0' \"$a\"; done; printf '\\1'; }} >> '{0}/argv'\nwhile [ $# -gt 1 ]; do [ \"$1\" = --add-dir ] && cp \"$2/.agents/agents/team-agent-leader.md\" '{0}/leader.md'; shift; done\nexit 0\n",
        rig.bin.display()));
    let set = rig.run(&["leader-role", "set", "--json", "--", "STORED-LEADER-TEXT"]);
    assert!(set.is_success(), "{}{}", set.stdout, set.stderr);
    let out = caller.run_cli_env(caller.root(), &[&["agy", "--external-leader", "--"], args].concat(), &[("PATH", &rig.path)]);
    let out = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let lines = rig.lines();
    let line = lines.iter().find(|line| line.iter().any(|a| a == "--add-dir")).unwrap_or_else(|| panic!("{lines:?} {out}"));
    assert_eq!(line.iter().filter(|a| a.starts_with("--agent")).count(), 1, "{line:?}");
    assert_eq!(line[line.iter().position(|a| a == "--agent").unwrap() + 1], "team-agent-leader");
    assert!(line.iter().any(|a| a == "--m68-flag") && !line.iter().any(|a| a == "core"), "{line:?}");
    (line.clone(), fs::read_to_string(rig.bin.join("leader.md")).unwrap())
}

#[track_caller]
fn assert_order(text: &str, parts: &[&str]) {
    let order: Vec<usize> = parts.iter().map(|part| text.find(part).unwrap_or_else(|| panic!("{part} not in {text}"))).collect();
    assert!(order.is_sorted(), "{order:?}: {text}");
    assert!(!text.contains("plugins:") && !text.contains("Team messages use only"), "nothing of a teammate's: {text}");
}

#[test]
fn control_an_agy_leader_without_an_agent_of_the_users() {
    let (_, text) = leader("m68-lead0", &["--m68-flag"]);
    assert_order(&text, &["name: team-agent-leader", "Operate teams only through", "STORED-LEADER-TEXT"]);
}

#[test]
fn an_agy_leader_runs_the_users_agent_with_the_leaders_duties() {
    let (_, text) = leader("m68-lead1", &["--agent", "core", "--m68-flag"]);
    for part in ["name: team-agent-leader", "description: Team Agent leader", "mainAgent: true", "tools: [read_file]"] {
        assert!(text.lines().any(|l| l == part), "{part} not in {text}");
    }
    assert_order(&text, &["name: team-agent-leader", "CORE-BODY-MARKER", "Operate teams only through", "STORED-LEADER-TEXT"]);
}
