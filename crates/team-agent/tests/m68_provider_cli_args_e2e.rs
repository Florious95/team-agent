//! M68 · every provider takes its own native launch arguments, through the public command
//! (backend:providers/every-provider-accepts-native-launch-arguments-except-the-managed-ones).
//!
//! Recording stand-ins for every provider CLI are on PATH: one native terminal program that plays
//! each screen, and the scripted structured peers. Everything is judged by the argv those programs
//! received, by what reached their input, and by what a refused command left behind. No model,
//! network or credential. The terminal profiles are macOS only, and so is this file.
#![cfg(target_os = "macos")]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
#[path = "e2e/framework.rs"]
pub mod framework;

use framework::{run_ta_env, wait_for_or_panic, TaResult, TestWorkspace};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt, path::{Path, PathBuf}, process::Command, time::Duration};

const SEAT: &str = "m68-seat";
const ROLE: &str = "M68-ROLE-DUTY";
/// The empty-composer hint of agy 1.5.22.
const HINT: &str = "Auto mode: edits & safe commands auto-approved (shift+tab to cycle)";
/// Unknown to every provider, with a value of two words and one that must not be expanded.
const ARGS: [&str; 5] = ["--m68-flag", "two words", "--m68-text", "{workspace} $HOME \"quoted\"", "--m68-switch"];
const CORE: &str = "M68-CORE-AGENT-BODY";
const CURSOR: &str = "2026.12.23-045d656";
/// The verified image of a structured seat must be a native file, so this one runs the scripted peer.
const PEER: &str = r#"
#include <signal.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>
static pid_t child;
static void forward(int s) { if (child > 0) kill(child, s); }
int main(int argc, char **argv) {
    char **a = calloc(argc + 2, sizeof *a);
    a[0] = "python3"; a[1] = SCRIPT;
    for (int i = 1; i < argc; i++) a[i + 1] = argv[i];
    signal(SIGTERM, forward);
    if (!(child = fork())) { signal(SIGTERM, SIG_DFL); execvp(a[0], a); _exit(127); }
    int s;
    while (waitpid(child, &s, 0) < 0) {}
    return WIFEXITED(s) ? WEXITSTATUS(s) : 128 + WTERMSIG(s);
}
"#;
/// Plays the screen of the program it is installed as, records every run, keeps a bracketed paste
/// in its input box, and writes each submitted text to `submitted`.
const CLI: &str = r##"
#include <libgen.h>
#include <mach-o/dyld.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>
static char session[37], cwd[4096], panel[1 << 13], draft[1 << 16], history[1 << 16], status[512];
static const char *bin;
static int cols;
static int is(const char *name) { return !strcmp(bin, name); }
static void quoted(FILE *out, const char *text) {
    fputc('"', out);
    for (const unsigned char *c = (const unsigned char *)text; *c; c++) {
        if (*c == '"' || *c == '\\') fprintf(out, "\\%c", *c);
        else if (*c < 32) fprintf(out, "\\u%04x", *c);
        else fputc(*c, out);
    }
    fputc('"', out);
}
/* One JSON line per run, written at once: seats and probes share the log. */
static void record(int argc, char **argv, int probe) {
    char *line; size_t size;
    FILE *memory = open_memstream(&line, &size), *log = fopen(LAB "/runs.log", "a");
    fprintf(memory, "{\"bin\":\"%s\",\"pid\":%d,\"probe\":%s,\"argv\":[", bin, getpid(), probe ? "true" : "false");
    for (int i = 0; i < argc; i++) { if (i) fputc(',', memory); quoted(memory, argv[i]); }
    fprintf(memory, "]}\n");
    fclose(memory);
    fwrite(line, 1, size, log);
    fclose(log);
}
/* The value of a flag, written "--flag value" or "--flag=value". */
static const char *value(int argc, char **argv, const char *flag) {
    size_t length = strlen(flag);
    for (int i = 0; i < argc; i++) {
        if (!strncmp(argv[i], flag, length) && argv[i][length] == '=') return argv[i] + length + 1;
        if (!strcmp(argv[i], flag) && i + 1 < argc) return argv[i + 1];
    }
    return NULL;
}
/* The conversation file the real program keeps, so that a stopped seat has something to resume. */
static void store(int argc, char **argv) {
    char path[9000], stamp[64];
    const char *root = value(argc, argv, "--session-dir");
    struct timespec t;
    clock_gettime(CLOCK_REALTIME, &t);
    strftime(stamp, sizeof stamp, "%Y-%m-%dT%H:%M:%S", gmtime(&t.tv_sec));
    snprintf(stamp + 19, sizeof stamp - 19, ".%03ldZ", t.tv_nsec / 1000000);
    if (is("claude")) {
        int at = snprintf(path, sizeof path, "%s/.claude", getenv("HOME"));
        mkdir(path, 0700);
        at += snprintf(path + at, sizeof path - at, "/projects");
        mkdir(path, 0700);
        path[at++] = '/';
        for (char *c = cwd; *c; c++) path[at++] = strchr("0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz", *c) ? *c : '-';
        path[at] = 0;
        mkdir(path, 0700);
        snprintf(path + at, sizeof path - at, "/%s.jsonl", session);
    } else if (is("pi") && root) snprintf(path, sizeof path, "%s/m68_%s.jsonl", root, session);
    else return;
    if (!access(path, F_OK)) return;
    FILE *out = fopen(path, "w");
    if (!out) return;
    if (is("pi")) fprintf(out, "{\"type\":\"session\",\"version\":3,\"id\":\"%s\",\"timestamp\":\"%s\",\"cwd\":\"%s\"}\n", session, stamp, cwd);
    fprintf(out, "{\"type\":\"%s\",\"id\":\"abc12345\",\"parentId\":null,\"sessionId\":\"%s\",\"cwd\":\"%s\",\"timestamp\":\"%s\",\"message\":{\"role\":\"user\",\"content\":\"earlier work\"}}\n",
        is("pi") ? "message" : "user", session, cwd, stamp);
    fclose(out);
}
/* The agent file this start of agy was given, kept because a leader's is deleted when it ends. */
static void keep_agent(int argc, char **argv) {
    const char *dir = value(argc, argv, "--add-dir"), *name = value(argc, argv, "--agent");
    char path[9000];
    int c;
    if (!dir || !name) return;
    snprintf(path, sizeof path, "%s/.agents/agents/%s.md", dir, name);
    FILE *in = fopen(path, "r"), *out = fopen(LAB "/agent.md", "w");
    while (in && (c = fgetc(in)) != EOF) fputc(c, out);
    fclose(out);
}
static void rule(void) { for (int i = 0; i < cols; i++) printf("─"); printf("\r\n"); }
static void block(const char *prompt, const char *text) {
    for (const char *at = text;;) {
        int length = (int)strcspn(at, "\n");
        printf("%s%.*s\r\n", at == text ? prompt : "  ", length < cols - 4 ? length : cols - 4, at);
        if (!at[length]) break;
        at += length + 1;
    }
}
static void draw(void) {
    printf("\x1b[?7l\x1b[?2004h\x1b[H\x1b[2J");
    if (is("antigravity")) {
        printf("      Antigravity CLI 1.5.22\r\n\r\n");
        if (*history) block("> ", history);
        printf("\r\n"); rule();
        block("> ", *draft ? draft : HINT);
        rule(); printf("%.*s", cols, status);
    } else if (is("codex")) {
        printf("  >_ OpenAI Codex (v0.177.3)\r\n\r\n");
        if (*history) block("› ", history);
        printf("\r\n"); block("› ", *draft ? draft : "Ask Codex to do anything");
        printf("\r\n  %s\r\n  ? for shortcuts", session);
    } else if (is("claude")) {
        printf("Claude Code\r\n\r\n");
        if (*history) block("❯ ", history);
        printf("\r\n"); rule();
        if (*draft) block("❯\u00a0", draft); else printf("❯\r\n");
        rule();
    } else if (is("pi")) {
        if (*history) block(" ", history);
        printf("\r\n"); rule(); block("", draft); rule(); printf("~/m68");
    } else if (is("grok")) {
        if (*panel) { printf("%s", panel); fflush(stdout); return; }
        if (*history) block("  ", history);
        printf("\r\n╭──────────────────────────────╮\r\n");
        for (const char *at = draft;;) {
            int length = (int)strcspn(at, "\n");
            printf("│ %s %.*s │\r\n", at == draft ? "❯" : " ", length, at);
            if (!at[length]) break;
            at += length + 1;
        }
        printf("╰──────── Grok ────────────────╯");
    } else if (is("node")) {
        if (*history) block("  ", history);
        printf("\r\n"); block("→ ", *draft ? draft : "Add a follow-up");
        printf("\r\nMock · 1.0%%  Run Everything\r\n/m68");
    } else if (is("kiro-cli")) {
        if (*history) block("  ", history);
        printf("kiro_default · mock · 4%%\r\n"); block("› ", *draft ? draft : " ask a question or describe a task ↵");
        printf("/copy to clipboard");
    } else {
        if (*history) block("  ", history);
        printf("\r\n"); block("❯ ", draft); printf(" / commands · ? help");
    }
    fflush(stdout);
}
/* What the session commands of Grok, Kiro and Pi show. */
static void command(void) {
    if (is("kiro-cli") && !strcmp(draft, "/session-id"))
        snprintf(history, sizeof history, "• Session ID: %s\n  Resume with: kiro-cli --resume-id %s", session, session);
    else if (is("pi") && !strcmp(draft, "/session"))
        snprintf(history, sizeof history, "Session Info\nFile: /m68/m68_%s.jsonl\nID: %s\nMessages", session, session);
    else if (is("grok") && !strcmp(draft, "/session-info")) {
        const char *rows[] = {"Session info   click or drag to copy", "Shell version:", "0.2.11", "Session ID:", session, "Working directory:", cwd, "Model: mock", "Tab switch  |", "Esc close"};
        int at = snprintf(panel, sizeof panel, "┌");
        for (int i = 0; i < 100; i++) at += snprintf(panel + at, sizeof panel - at, "─");
        at += snprintf(panel + at, sizeof panel - at, "┐\r\n");
        for (int i = 0; i < 10; i++) at += snprintf(panel + at, sizeof panel - at, "│%-100s│\r\n", rows[i]);
        at += snprintf(panel + at, sizeof panel - at, "└");
        for (int i = 0; i < 100; i++) at += snprintf(panel + at, sizeof panel - at, "─");
        snprintf(panel + at, sizeof panel - at, "┘");
    }
}
static const char *answer(int argc, char **argv) {
    const char *first = argc ? argv[0] : "";
    for (int i = 0; i < argc; i++) if (!strcmp(argv[i], "--version"))
        return is("antigravity") ? "1.5.22" : is("codex") ? "codex-cli 0.177.3" : is("claude") ? "2.1.354 (Claude Code)"
            : is("grok") ? "grok 0.2.11 (abc123)" : is("kiro-cli") ? "kiro-cli 2.28.0" : is("node") ? "2026.12.23-045d656" : "1.0.0";
    for (int i = 0; i < argc; i++) if (!strcmp(argv[i], "--list-models"))
        return is("pi") ? "provider   model              context  max-out  thinking  images\nanthropic  claude-sonnet-4-6  200k     32k      yes       yes"
            : is("node") ? "Available models\nmock - Mock\nTip: use --model <id> (or /model <id> in interactive mode) to switch."
            : is("kiro-cli") ? "{\"default_model\":\"mock\",\"models\":[{\"model_id\":\"mock\",\"model_name\":\"Fixture\",\"context_window_tokens\":8192}]}" : "gpt-5.5";
    if (!strcmp(first, "models")) return is("grok")
        ? "You are logged in with grok.com.\nDefault model: mock\nAvailable models:\n- mock (default)"
        : "Fetching available models...\ngemini-helium-high\tGemini Helium (High)";
    if (!strcmp(first, "debug"))
        return "{\"models\":[{\"slug\":\"gpt-6.3-astra\",\"visibility\":\"list\",\"supported_reasoning_levels\":[{\"effort\":\"high\"}]}]}";
    if (is("claude")) for (int i = 0; i < argc; i++) if (!strcmp(argv[i], "--no-session-persistence"))
        return "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"team-agent-model-catalog\",\"response\":{\"models\":[{\"value\":\"claude-m68\",\"resolvedModel\":\"claude-m68\",\"supportedEffortLevels\":[\"high\"]}]}}}";
    if (!strcmp(first, "agent") || !strcmp(first, "mcp")) return "";
    return NULL;
}
int main(int argc, char **argv) {
    char self[4096];
    unsigned size = sizeof self;
    if (_NSGetExecutablePath(self, &size)) return 3;
    bin = basename(strdup(self));
    argc--; argv++;
    if (is("node") && argc) { argc--; argv++; } /* the bundled script */
    const char *said = answer(argc, argv);
    record(argc, argv, said != NULL);
    if (said) {
        if (is("antigravity")) usleep(400000); /* long enough to be seen running, as the real one is */
        puts(said);
        return 0;
    }
    if (is("antigravity")) keep_agent(argc, argv);
    if (!isatty(0)) return 0;
    getcwd(cwd, sizeof cwd);
    const char *kept[] = {"--session-id", "--resume", "--session", "--conversation"}, *known = NULL;
    for (int i = 0; i < 4 && !known; i++) known = value(argc, argv, kept[i]);
    /* codex resume OPTIONS <uuid> */
    if (argc && !strcmp(argv[0], "resume")) for (int i = 1; i < argc; i++) if (strlen(argv[i]) == 36 && argv[i][8] == '-') known = argv[i];
    if (known && strlen(known) == 36) strcpy(session, known);
    else snprintf(session, sizeof session, "5ff81175-e76b-412f-9549-%012d", getpid());
    store(argc, argv);
    for (int i = 0; i < argc; i++) {
        char *seat = strstr(argv[i], "team-agent-seat ");
        if (seat && strstr(seat, "session=")) snprintf(status, sizeof status, "%.*s%s", (int)(strstr(seat, "session=") - seat) + 8, seat, session);
    }
    alarm(180); /* never outlives a test by much */
    struct termios raw;
    tcgetattr(0, &raw);
    cfmakeraw(&raw);
    tcsetattr(0, TCSANOW, &raw);
    static char pending[1 << 16];
    size_t held = 0;
    int pasting = 0, shown = 0;
    for (;;) {
        struct winsize window;
        ioctl(0, TIOCGWINSZ, &window);
        cols = window.ws_col;
        if (cols != shown) { draw(); shown = cols; }
        struct pollfd ready = {0, POLLIN, 0};
        if (poll(&ready, 1, 50) <= 0) {
            if (held == 1 && *pending == 27) { held = 0; *panel = 0; draw(); } /* a bare Escape */
            continue;
        }
        ssize_t got = read(0, pending + held, sizeof pending - held - 1);
        if (got <= 0) return 0;
        held += (size_t)got;
        pending[held] = 0;
        size_t at = 0;
        while (at < held) {
            if (pending[at] == 27) {
                if (held - at < 6) break; /* the rest of a paste marker is still coming */
                if (!strncmp(pending + at, "\x1b[200~", 6)) pasting = 1;
                else if (!strncmp(pending + at, "\x1b[201~", 6)) pasting = 0;
                else { at++; continue; }
                at += 6;
                continue;
            }
            char c = pending[at++];
            size_t length = strlen(draft);
            if (c == '\r' && !pasting) {
                if (!length) continue;
                if (!strcmp(draft, "/exit") || !strcmp(draft, "/quit")) return 0;
                if (*draft == '/') { command(); *draft = 0; continue; }
                FILE *out = fopen(LAB "/submitted", "a");
                fprintf(out, "%s\n", draft);
                fclose(out);
                strcpy(history, draft);
                *draft = 0;
            } else if (length + 1 < sizeof draft) {
                draft[length] = c == '\r' ? '\n' : c;
                draft[length + 1] = 0;
            }
        }
        memmove(pending, pending + at, held - at);
        held -= at;
        draw();
    }
}
"##;

fn model(provider: &str) -> &'static str {
    match provider {
        "agy" | "gemini_cli" => "gemini-helium-high",
        "codex" => "gpt-6.3-astra",
        "codex_app_server" | "copilot" => "gpt-5.5",
        "pi" | "pi_tui" => "anthropic/claude-sonnet-4-6",
        "claude" | "claude_tui" => "claude-m68",
        "grok_acp" | "cursor_acp" | "claude_stream" => "m1",
        _ => "mock",
    }
}

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// The value of a flag, written `--flag value` or `--flag=value`.
fn after(argv: &[String], flag: &str) -> Option<String> {
    argv.iter().enumerate().find_map(|(at, arg)| if arg == flag { argv.get(at + 1).cloned() } else { arg.strip_prefix(flag)?.strip_prefix('=').map(Into::into) })
}

fn files(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir).into_iter().flatten().flatten()
        .flat_map(|entry| if entry.path().is_dir() { files(&entry.path()) } else { vec![entry.path()] }).collect()
}

/// `args` stand once, in order, after everything else but the subcommand that must end the command.
#[track_caller]
fn assert_placed(provider: &str, argv: &[String], args: &[&str]) {
    let last = match provider {
        "grok_acp" => &["stdio"][..],
        "cursor_acp" => &["acp"],
        _ => &[],
    };
    let expected = [args, last].concat();
    assert!(argv.len() >= expected.len() && argv[argv.len() - expected.len()..] == expected[..], "{provider}: {argv:?} should end with {expected:?}");
    for arg in args {
        assert_eq!(argv.iter().filter(|given| given == arg).count(), 1, "{provider}: {arg:?} once in {argv:?}");
    }
    let model = model(provider);
    assert!(argv.iter().any(|arg| arg.contains(model)), "{provider}: the managed model stays: {argv:?}");
}

/// The start continues the conversation it left, for the programs that take its ID on the command line.
#[track_caller]
fn assert_resumed(provider: &str, argv: &[String]) {
    let resumed = match provider {
        "agy" => after(argv, "--conversation").is_some(),
        "codex" => argv[0] == "resume",
        "pi" | "pi_tui" => after(argv, "--session").is_some(),
        "grok" | "cursor" | "claude" | "claude_tui" | "claude_stream" | "copilot" => after(argv, "--resume").is_some(),
        // A structured peer is given the ID over its protocol; the other two have none.
        _ => true,
    };
    assert!(resumed, "{provider}: {argv:?}");
}

fn everything(out: &TaResult) -> String {
    format!("{}{}", out.stdout, out.stderr)
}

struct Lab {
    ws: TestWorkspace,
    provider: &'static str,
    dir: PathBuf,
    path: String,
}

impl Lab {
    /// A workspace with no team yet, and the stand-ins on PATH ahead of any real CLI.
    fn new(provider: &'static str) -> Self {
        let ws = TestWorkspace::new("m68").with_owned_caller();
        let dir = ws.caller.as_ref().unwrap().root().join("m68");
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let script = match provider {
            "codex_app_server" => Some(("codex", "fake_codex.py", include_str!("fixtures/m39/fake_codex.py"))),
            "claude_stream" => Some(("claude", "fake_claude_stream.py", include_str!("fixtures/m52/fake_claude_stream.py"))),
            "grok_acp" => Some(("grok", "fake_acp.py", include_str!("fixtures/m52/fake_acp.py"))),
            "cursor_acp" => Some(("node", "fake_acp.py", include_str!("fixtures/m52/fake_acp.py"))),
            _ => None,
        };
        let build = |source: &str, define: String, image: &Path| {
            fs::write(dir.join("image.c"), source).unwrap();
            let built = Command::new("cc").arg(define).arg(format!("-DHINT={HINT:?}")).arg("-o").arg(image).arg(dir.join("image.c")).output().unwrap();
            assert!(built.status.success(), "fixture: {}", String::from_utf8_lossy(&built.stderr));
        };
        let image = dir.join("image");
        if let Some((_, name, text)) = script {
            fs::write(dir.join("fake_acp.py"), include_str!("fixtures/m52/fake_acp.py")).unwrap();
            fs::write(dir.join(name), text).unwrap();
            let version = if provider == "grok_acp" { "grok 2.0.25 (d45bc0d81417, public 1.0.116) [unified]" } else { CURSOR };
            fs::write(dir.join("acp.json"), json!({"version": version}).to_string()).unwrap();
            build(PEER, format!("-DSCRIPT={:?}", dir.join(name)), &image);
        } else {
            build(CLI, format!("-DLAB={dir:?}"), &image);
        }
        let names = match script {
            Some((name, ..)) => vec![name],
            None => vec!["antigravity", "codex", "grok", "kiro-cli", "pi", "claude", "copilot", "gemini", "node"],
        };
        for name in names {
            match name {
                "node" => {
                    let install = dir.join("versions").join(CURSOR);
                    fs::create_dir_all(&install).unwrap();
                    fs::copy(&image, install.join("node")).unwrap();
                    fs::write(install.join("index.js"), "").unwrap();
                    executable(&install.join("cursor-agent"), &format!("#!/bin/sh\nexec '{0}/node' '{0}/index.js' \"$@\"\n", install.display()));
                    std::os::unix::fs::symlink(install.join("cursor-agent"), bin.join("cursor-agent")).unwrap();
                }
                _ => drop(fs::copy(&image, bin.join(name)).unwrap()),
            }
        }
        // agy is reached through a wrapper of the user's, which must see every run.
        executable(&bin.join("agy"), &format!("#!/bin/sh\nexec '{}/antigravity' \"$@\"\n", bin.display()));
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        Self { ws, provider, dir, path }
    }

    fn home(&self) -> &Path {
        self.ws.caller.as_ref().unwrap().home()
    }

    fn run(&self, args: &[&str]) -> TaResult {
        let out = run_ta_env(&self.ws, args, &[("PATH", &self.path)]);
        if self.ws.state_json_path().exists() {
            if let Some(socket) = self.ws.read_state()["tmux_socket"].as_str().map(Path::new).filter(|path| path.exists()) {
                self.ws.register_owned_tmux_socket(socket);
            }
        }
        out
    }

    fn start(&self, extra: &[&str]) -> TaResult {
        let bypass = if self.provider.starts_with("pi") { "false" } else { "true" };
        self.run(&[&["start", SEAT, "--provider", self.provider, "--model", model(self.provider), "--bypass", bypass, "--role", ROLE], extra, &["--json"]].concat())
    }

    #[track_caller]
    fn ok(&self, extra: &[&str]) -> Value {
        let out = self.start(extra);
        assert!(out.is_success(), "{} start {extra:?}: {}", self.provider, everything(&out));
        out.json()
    }

    /// Refused for the stated reason, with no value repeated.
    #[track_caller]
    fn refused(&self, args: &Value, reason: &[&str]) {
        let args = args.to_string();
        for extra in [&["--cli-args", args.as_str()][..], &["--cli-args", args.as_str(), "--dry-run"]] {
            let out = self.start(extra);
            let text = everything(&out).replace("\\\"", "\"");
            assert!(!out.is_success(), "{} accepted {extra:?}: {text}", self.provider);
            for part in reason {
                assert!(text.contains(part), "{} {extra:?}: expected {part:?} in {text}", self.provider);
            }
            assert!(!text.contains("M68-SECRET"), "a value was printed: {text}");
        }
    }

    /// No team, role, pane or provider process came of it.
    #[track_caller]
    fn assert_untouched(&self) {
        let team = self.ws.path().join(".team");
        let role = files(&team).into_iter().find(|path| path.extension().is_some_and(|ext| ext == "md"));
        assert!(role.is_none() && !self.ws.state_json_path().exists(), "{}: left behind {:?}", self.provider, files(&team));
        assert_eq!(self.launches(), Vec::<Vec<String>>::new(), "{}", self.provider);
    }

    #[track_caller]
    fn stop(&self) {
        let out = self.run(&["stop", SEAT, "--json"]);
        assert!(out.is_success(), "{} stop: {}", self.provider, everything(&out));
    }

    /// The next start keeps the conversation, where a stopped seat of this program can.
    #[track_caller]
    fn start_again(&self, extra: &[&str]) -> Value {
        if self.provider == "copilot" {
            // Copilot lists its conversations in one database.
            let id = after(&self.launches()[0], "--session-id").unwrap();
            fs::create_dir_all(self.home().join(".copilot")).unwrap();
            let store = rusqlite::Connection::open(self.home().join(".copilot/session-store.db")).unwrap();
            store.execute("create table sessions (id text primary key, cwd text, updated_at integer)", []).unwrap();
            store.execute("insert into sessions values (?1, ?2, 1)", [id.as_str(), self.root()]).unwrap();
        }
        if self.provider == "claude_stream" {
            // Its conversation exists once a turn has ended.
            let sent = self.run(&["send", SEAT, "M68-HELLO", "--json"]);
            assert!(sent.is_success(), "{}", everything(&sent));
            wait_for_or_panic("a finished turn", || fs::read_to_string(self.dir.join("claude.log")).unwrap().contains("\"done\""), Duration::from_secs(10));
        }
        self.stop();
        // Kiro resume is not admitted by the product.
        let session = if self.provider == "kiro" { "fresh" } else { "preserve" };
        let receipt = self.ok(&[extra, &["--session", session]].concat());
        assert_eq!(self.launches().len(), 2, "{}: {receipt}", self.provider);
        receipt
    }

    fn root(&self) -> &str {
        self.ws.path().to_str().unwrap()
    }

    /// The user's own agy agent, as a file of theirs: an unquoted colon in the description, the
    /// built-in instructions switched off, a hook beside it and a restricted tool list.
    fn agent(&self, dir: &Path, name: &str, body: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("hooks.json"), "{}").unwrap();
        let path = dir.join(format!("{name}.md"));
        fs::write(&path, format!("---\nname: {name}\ndescription: Main agent: thinking and execution only.\nmainAgent: true\nsubagent: false\nexcludeDefaultComponents: true\nhooks: [hooks.json]\ntools: [read_file, run_command, send_message]\n---\n\n{body}\n")).unwrap();
        path
    }

    fn project_agents(&self) -> PathBuf {
        self.ws.path().join(".agents/agents")
    }

    /// The agent file the last start of agy ran with.
    fn composed(&self) -> String {
        fs::read_to_string(self.dir.join("agent.md")).unwrap()
    }

    /// `team-agent agy` in the user's own terminal, which stands in the caller's directory.
    fn leader(&self) -> std::process::Output {
        let caller = self.ws.caller.as_ref().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command.args(["agy", "--external-leader", "--json"]).current_dir(caller.root()).env("PATH", &self.path);
        caller.configure_command(&mut command);
        command.output().unwrap()
    }

    #[track_caller]
    fn route(&self, args: &[&str]) {
        let out = self.run(&[&["route"], args].concat());
        assert!(out.is_success(), "route {args:?}: {}", everything(&out));
    }

    fn submitted(&self) -> String {
        fs::read_to_string(self.dir.join("submitted")).unwrap_or_default()
    }

    /// (argv, whether it only asked for a version, a catalog or a check) of every provider run.
    fn runs(&self) -> Vec<(Vec<String>, bool)> {
        let log = match self.provider {
            "codex_app_server" => "codex.log",
            "claude_stream" => "claude.log",
            "grok_acp" | "cursor_acp" => "acp.log",
            _ => "runs.log",
        };
        fs::read_to_string(self.dir.join(log)).unwrap_or_default().lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok()).filter(|entry| entry["argv"].is_array())
            .map(|entry| {
                let mut argv: Vec<String> = serde_json::from_value(entry["argv"].clone()).unwrap();
                argv.retain(|arg| !arg.ends_with("/index.js"));
                let probe = entry["probe"].as_bool().unwrap_or_else(|| match self.provider {
                    "codex_app_server" => !argv.iter().any(|arg| arg == "app-server"),
                    "claude_stream" => !argv.iter().any(|arg| arg == "--session-id" || arg == "--resume"),
                    "grok_acp" => argv.last().is_none_or(|arg| arg != "stdio"),
                    _ => argv.last().is_none_or(|arg| arg != "acp"),
                });
                (argv, probe)
            }).collect()
    }

    /// The argv of every start of the seat itself.
    fn launches(&self) -> Vec<Vec<String>> {
        self.runs().into_iter().filter(|(_, probe)| !probe).map(|(argv, _)| argv).collect()
    }
}

fn unknown_arguments(provider: &'static str) {
    let lab = Lab::new(provider);
    let args = json!(ARGS).to_string();
    lab.ok(&["--cli-args", &args]);
    assert_eq!(lab.launches().len(), 1, "{:?}", lab.launches());
    assert_placed(provider, &lab.launches()[0], &ARGS);
    // The same arguments change nothing on a running seat.
    let same = lab.ok(&["--cli-args", &args]);
    assert_eq!(lab.launches().len(), 1, "{same}");
    // They are kept: the next start needs no second mention.
    lab.start_again(&[]);
    assert_placed(provider, &lab.launches()[1], &ARGS);
    assert_resumed(provider, &lab.launches()[1]);
    // Questions about the installation are asked without them.
    let probes: Vec<_> = lab.runs().into_iter().filter(|(_, probe)| *probe).collect();
    assert!(!format!("{probes:?}").contains("--m68"), "{probes:?}");
}

/// A seat that has no arguments leaves no trace of them, so one started before the upgrade is the
/// same seat after it, and starting it again does nothing.
fn control(provider: &'static str) {
    let lab = Lab::new(provider);
    lab.ok(&[]);
    let kept = files(&lab.ws.path().join(".team")).into_iter()
        .filter(|path| fs::read_to_string(path).is_ok_and(|text| text.contains("cli_args") || text.contains("\"arguments\":[]"))).collect::<Vec<_>>();
    assert_eq!(kept, Vec::<PathBuf>::new(), "{provider}");
    lab.ok(&[]);
    assert_eq!(lab.launches().len(), 1, "{:?}", lab.launches());
    lab.start_again(&[]);
    assert_resumed(provider, &lab.launches()[1]);
}

macro_rules! every_provider {
    ($($provider:ident)*) => {
        mod takes_unknown_arguments { $(#[test] fn $provider() { super::unknown_arguments(stringify!($provider)); })* }
        mod control_without_arguments { $(#[test] fn $provider() { super::control(stringify!($provider)); })* }
    };
}
every_provider! { agy codex grok cursor kiro pi_tui claude_tui claude pi copilot gemini_cli codex_app_server grok_acp cursor_acp claude_stream }

/// Each program's own managed flags are refused, in a real start and in a dry run, before anything
/// is written or opened. The refusal gives the position, the flag and what to use instead.
#[test]
fn managed_flags_are_refused_before_anything_is_written() {
    for (provider, managed) in [
        ("agy", "--conversation"), ("codex", "--sandbox"), ("grok", "--leader-socket"), ("cursor", "--workspace"),
        ("kiro", "--resume-id"), ("pi_tui", "--session"), ("claude_tui", "--allowedTools"), ("claude", "--mcp-config"),
        ("pi", "--session-id"), ("copilot", "--additional-mcp-config"), ("gemini_cli", "--approval-mode"),
        ("codex_app_server", "--listen"), ("grok_acp", "--leader-socket"), ("cursor_acp", "--api-key"),
        ("claude_stream", "--permission-prompt-tool"),
    ] {
        let lab = Lab::new(provider);
        let by = format!("is managed by Team Agent for provider {provider}");
        lab.refused(&json!([managed, "M68-SECRET"]), &[&format!("cli_args[0]: {managed} {by}"), "; remove it"]);
        lab.refused(&json!(["--m68", "--model", "M68-SECRET"]), &[&format!("cli_args[1]: --model {by}"), "; use --model"]);
        lab.assert_untouched();
    }
}

#[test]
fn managed_flags_are_refused_in_every_spelling() {
    for (provider, args, reason) in [
        ("agy", json!(["--model=M68-SECRET"]), "cli_args[0]: --model is managed by Team Agent for provider agy; use --model"),
        ("claude", json!(["--effort", "M68-SECRET"]), "cli_args[0]: --effort is managed by Team Agent for provider claude; use --effort"),
        ("claude", json!(["--dangerously-skip-permissions"]), "cli_args[0]: --dangerously-skip-permissions is managed by Team Agent for provider claude; use --bypass true"),
        ("codex", json!(["-mM68-SECRET"]), "is managed by Team Agent for provider codex; use --model"),
        ("codex", json!(["-c", "developer_instructions=M68-SECRET"]), "is managed by Team Agent for provider codex; remove it"),
        ("kiro", json!(["--agent", "M68-SECRET"]), "Kiro runs Team Agent's own agent file and a merged one cannot be verified; remove it"),
        ("fake", json!(["--m68"]), "cli_args is not supported for provider fake"),
    ] {
        let lab = Lab::new(provider);
        lab.refused(&args, &[reason]);
        lab.assert_untouched();
    }
}

#[test]
fn a_running_seat_keeps_its_arguments_until_it_is_stopped() {
    let lab = Lab::new("copilot");
    lab.ok(&[]);
    lab.refused(&json!(["--m68"]), &["is running; run", "before changing its configuration"]);
    lab.refused(&json!(["--session-id", "M68-SECRET"]), &["cli_args[0]: --session-id is managed by Team Agent"]);
    let again = lab.ok(&[]);
    assert_eq!((lab.launches().len(), &again["skipped"][0]["agent"]), (1, &json!(SEAT)), "{again}");
}

#[test]
fn an_empty_list_takes_the_arguments_away() {
    for provider in ["copilot", "codex"] {
        let lab = Lab::new(provider);
        lab.ok(&["--cli-args", r#"["--m68"]"#]);
        assert_placed(provider, &lab.launches()[0], &["--m68"]);
        lab.start_again(&["--cli-args", "[]"]);
        assert!(!lab.launches()[1].contains(&"--m68".into()), "{:?}", lab.launches()[1]);
        let roles: Vec<_> = files(&lab.ws.path().join(".team")).into_iter().filter(|path| path.ends_with(format!("agents/{SEAT}.md"))).collect();
        assert!(!roles.is_empty() && roles.iter().all(|path| !fs::read_to_string(path).unwrap().contains("cli_args")), "{roles:?}");
    }
}

/// Only Pi has an RPC mode. Any other seat, even with the same words, reads its mail on its terminal.
#[test]
fn a_seat_with_arguments_still_receives_messages_on_its_terminal() {
    for provider in ["claude", "copilot", "agy"] {
        let lab = Lab::new(provider);
        lab.ok(&["--cli-args", r#"["--mode","rpc"]"#]);
        assert_placed(provider, &lab.launches()[0], &["--mode", "rpc"]);
        let sent = lab.run(&["send", SEAT, "M68-HELLO", "--detail", "--json"]);
        let receipt = sent.json();
        assert_eq!((sent.exit_code, &receipt["delivery"]), (0, &json!("physical")), "{provider}: {receipt}");
        wait_for_or_panic("the message at the program", || lab.submitted().contains("M68-HELLO"), Duration::from_secs(10));
        assert_eq!(lab.submitted().matches("M68-HELLO").count(), 1, "{provider}: {}", lab.submitted());
        let state = lab.ws.read_state().to_string();
        assert!(!state.contains("pi_rpc"), "{provider}: {state}");
    }
}

/// The text has these parts, once each and in this order.
#[track_caller]
fn assert_order(text: &str, parts: &[&str]) {
    let at: Vec<_> = parts.iter().map(|part| (text.matches(part).count(), text.find(part))).collect();
    assert!(at.iter().all(|(count, _)| *count == 1) && at.windows(2).all(|pair| pair[0].1 < pair[1].1), "{parts:?} at {at:?} in\n{text}");
}

/// What Team Agent took over from the user's agent: every setting as it was, under its own name.
#[track_caller]
fn assert_core_settings(text: &str, name: &str, dir: &Path) {
    let head = text.strip_prefix("---\n").and_then(|text| text.split_once("\n---\n")).unwrap_or_else(|| panic!("no front matter:\n{text}")).0;
    for line in [format!("name: {name}"), "excludeDefaultComponents: true".into(), "mainAgent: true".into(), "subagent: false".into()] {
        assert_eq!(head.lines().filter(|given| given.replace('"', "") == line).count(), 1, "{line:?} in\n{head}");
    }
    assert!(!head.contains("Main agent:"), "the owned description replaces the user's:\n{head}");
    assert!(head.contains(dir.join("hooks.json").to_str().unwrap()), "the hook is still found:\n{head}");
    let tools: Vec<_> = ["read_file", "edit_file", "write_file", "run_command", "manage_task", "search_web", "send_message"].into_iter().filter(|tool| head.contains(tool)).collect();
    assert_eq!(tools, ["read_file", "run_command", "send_message"], "the user's tools, no more and no fewer:\n{head}");
}

/// The delivery note names this seat's own server: `<plugin>_<server>`, both with one 16-digit key.
#[track_caller]
fn note(text: &str) -> String {
    let server = text.split_once("Team messages use only the MCP server ").and_then(|(_, rest)| rest.split_once(':')).unwrap_or_else(|| panic!("no delivery note:\n{text}")).0;
    let hex = |key: &str| key.len() == 16 && key.bytes().all(|byte| byte.is_ascii_hexdigit());
    assert!(server.strip_prefix("team-").and_then(|rest| rest.split_once("_team_")).is_some_and(|(plugin, server)| hex(plugin) && hex(server)), "{server}");
    format!("Team messages use only the MCP server {server}: call its send_message tool (arguments to and content). A built-in send_message that takes a conversation ID as its recipient is not the team tool; never use it for team messages. Only if this turn's tools give you no way to call that MCP server, use run_command in the workspace to run team-agent send <recipient> --stdin with the message on standard input. Never use the CLI after attempting the MCP call for that message, even on failure or uncertainty.\n\n")
}

/// `start --provider agy --model gemini-helium-high --bypass true --cli-args '["--agent","core"]'`:
/// the seat runs the user's agent with its duties and the team tools added, now and when resumed.
#[test]
fn agy_runs_the_users_agent_together_with_its_team_duties() {
    let lab = Lab::new("agy");
    let source = lab.agent(&lab.project_agents(), "core", CORE);
    let before = fs::read_to_string(&source).unwrap();
    let cli_args = ["--cli-args", r#"["--agent","core"]"#];

    let plan = lab.ok(&[&cli_args[..], &["--dry-run"]].concat());
    assert_eq!((&plan["dry_run"], &plan["steps"][0]["declaration"]["cli_args"]), (&json!(true), &json!(["--agent", "core"])), "{plan}");
    lab.assert_untouched();

    lab.ok(&cli_args);
    let argv = &lab.launches()[0];
    let name = after(argv, "--agent").unwrap();
    assert!(name.starts_with("team-") && argv.iter().filter(|arg| arg.starts_with("--agent")).count() == 1, "{argv:?}");
    assert!(!argv.contains(&"core".into()) && argv.contains(&"--dangerously-skip-permissions".into()), "{argv:?}");
    assert_eq!(after(argv, "--model").as_deref(), Some("gemini-helium-high"), "{argv:?}");
    let composed = lab.composed();
    assert_core_settings(&composed, &name, &lab.project_agents());
    assert_order(&composed, &[&note(&composed), CORE, ROLE]);
    assert_eq!(fs::read_to_string(&source).unwrap(), before, "the user's file is only read");

    let sent = lab.run(&["send", SEAT, "M68-HELLO", "--json"]);
    assert!(sent.is_success() && lab.submitted().contains("M68-HELLO"), "{}", everything(&sent));

    // The next start reads the user's file again.
    lab.agent(&lab.project_agents(), "core", "M68-CORE-EDITED");
    lab.start_again(&[]);
    let argv = &lab.launches()[1];
    assert_resumed("agy", argv);
    assert!(!argv.contains(&"core".into()), "{argv:?}");
    let composed = lab.composed();
    assert_order(&composed, &[&note(&composed), "M68-CORE-EDITED", ROLE]);
}

#[test]
fn agy_refuses_an_agent_it_cannot_find_or_take() {
    let lab = Lab::new("agy");
    lab.refused(&json!(["--agent", "core"]), &["agy agent \"core\" not found in ", "/.agents/agents or ~/.gemini/config/agents"]);
    lab.agent(&lab.project_agents(), "core", CORE);
    lab.refused(&json!(["--agent", "core", "--agent=core"]), &["cli_args[2]: --agent may appear only once"]);
    lab.assert_untouched();
}

/// One `route set agy` serves the teammate and the leader. The agent is the user's global one.
#[test]
fn a_routed_agy_agent_reaches_the_teammate_and_the_leader() {
    let lab = Lab::new("agy");
    let agents = lab.home().join(".gemini/config/agents");
    lab.agent(&agents, "core", CORE);
    lab.route(&["set", "agy", "--", "--agent", "core"]);
    lab.route(&["enable"]);
    lab.ok(&[]);
    let name = after(&lab.launches()[0], "--agent").unwrap();
    let composed = lab.composed();
    assert_core_settings(&composed, &name, &agents);
    assert_order(&composed, &[&note(&composed), CORE, ROLE]);

    let leader = lab.leader();
    let launches = lab.launches();
    assert_eq!(launches.len(), 2, "leader: {leader:?}");
    assert_eq!(after(&launches[1], "--agent").as_deref(), Some("team-agent-leader"), "{launches:?}");
    assert!(!launches[1].contains(&"core".into()), "{launches:?}");
    let composed = lab.composed();
    assert_core_settings(&composed, "team-agent-leader", &agents);
    assert_order(&composed, &[CORE, "Operate teams only through"]);
    assert!(!composed.contains("Team messages use only"), "the note is for teammates:\n{composed}");
}

/// A route is for every start on the machine, so what a teammate cannot take from it is left out
/// and named. The rest comes before the seat's own arguments.
#[test]
fn a_teammate_skips_the_managed_part_of_a_route_and_says_so() {
    let lab = Lab::new("codex");
    lab.route(&["set", "codex", "--", "--model", "M68-SECRET", "--m68-route"]);
    lab.route(&["enable"]);
    let receipt = lab.ok(&["--cli-args", r#"["--m68-role"]"#]);
    assert_placed("codex", &lab.launches()[0], &["--m68-route", "--m68-role"]);
    assert_eq!(receipt["steps"][0]["route_ignored"], json!(["--model"]), "{receipt}");
    assert!(!receipt.to_string().contains("M68-SECRET") && !lab.launches()[0].contains(&"M68-SECRET".into()), "{receipt}");
    lab.stop();
    let out = lab.run(&["start", SEAT]);
    assert!(out.is_success() && everything(&out).contains(&format!("Route ignored for {SEAT}: --model\n")), "{}", everything(&out));
    assert_placed("codex", &lab.launches()[1], &["--m68-route", "--m68-role"]);
}

#[test]
fn the_seats_own_agy_agent_wins_over_the_routed_one() {
    let lab = Lab::new("agy");
    lab.agent(&lab.project_agents(), "core", CORE);
    lab.agent(&lab.project_agents(), "other", "M68-OTHER-AGENT-BODY");
    lab.route(&["set", "agy", "--", "--agent", "core"]);
    lab.route(&["enable"]);
    let receipt = lab.ok(&["--cli-args", r#"["--agent","other"]"#]);
    let composed = lab.composed();
    assert!(composed.contains("M68-OTHER-AGENT-BODY") && !composed.contains(CORE), "{composed}");
    assert_eq!(receipt["steps"][0]["route_ignored"], json!(["--agent"]), "{receipt}");
}
