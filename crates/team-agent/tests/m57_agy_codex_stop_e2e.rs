//! M57: a teammate CLI that nobody typed into takes a send and a stop, and a stop whose CLI exits
//! late still ends as stopped. Each case runs the real binary through start, send, stop and doctor on
//! a private tmux server with an isolated HOME. agy and Codex are one small native program, so no
//! model or credential is involved.
//!
//! What it draws was read from the real CLIs. agy 1.5.22 shows a hint in its empty composer and, when
//! the pane is narrower than the hint, cuts it to the pane width less one and ends it with "...".
//! Codex 0.177.3 keeps "/exit" in its composer after Enter until the process ends; in the reported
//! stop that outlived the 20 second stop budget.
#![cfg(target_os = "macos")]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "e2e/framework.rs"]
pub mod framework;

use framework::{pid_is_running, run_ta_env, wait_for_or_panic, TaResult, TestWorkspace};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const TEAM: &str = "m57";
const SEAT: &str = "worker";
/// A second seat that is never touched, so the team and its tmux server outlive the first.
const PEER: &str = "peer";
/// agy's hint in Auto mode, the default agent mode.
const HINT: &str = "Auto mode: edits & safe commands auto-approved (shift+tab to cycle)";
/// A pane narrower than the hint.
const NARROW: &str = "64";

/// Draws agy or Codex by its own name. Reads exit_ms beside itself: how long the process lives after
/// "/exit" and Enter (-1: for ever). Appends every submitted message to "submitted".
const CLI: &str = r##"
#include <mach-o/dyld.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>
static char dir[4096], session[37], draft[1 << 16], history[1 << 16], hint[] = HINT;
static int agy, cols;
static long long now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000LL + t.tv_nsec / 1000000;
}
static FILE *beside(const char *name, const char *mode) {
    char path[5000];
    snprintf(path, sizeof path, "%s/%s", dir, name);
    return fopen(path, mode);
}
static void row(const char *lead, const char *text, int length) {
    int room = cols - (int)strlen(lead);
    printf("%s%.*s\r\n", lead, length < room ? length : room, text);
}
/* Text under a prompt: later rows are indented, and each is cut at the pane's edge. */
static void block(const char *prompt, const char *text) {
    char lead[16];
    snprintf(lead, sizeof lead, "%s ", prompt);
    for (const char *at = text;; ) {
        int length = (int)strcspn(at, "\n");
        /* the Codex prompt is one column but three bytes */
        if (at == text && !agy) { printf("%s%.*s\r\n", lead, length < cols - 2 ? length : cols - 2, at); }
        else row(at == text ? lead : "  ", at, length);
        if (!at[length]) break;
        at += length + 1;
    }
}
static void rule(void) {
    for (int i = 0; i < cols; i++) printf("─");
    printf("\r\n");
}
static void draw(const char *status) {
    printf("\x1b[?7l\x1b[?2004h\x1b[H\x1b[2J");
    if (agy) {
        printf("      Antigravity CLI 1.5.22\r\n      Gemini Helium (High)\r\n\r\n");
        if (*history) block(">", history);
        printf("\r\n");
        rule();
        if (*draft) block(">", draft);
        else if (2 + (int)strlen(hint) < cols) printf("> %s\r\n", hint);
        else printf("> %.*s...\r\n", cols - 6, hint);
        rule();
        printf("%.*s", cols, status);
    } else {
        printf("  >_ OpenAI Codex (v0.177.3)\r\n\r\n");
        if (*history) block("›", history);
        printf("\r\n");
        block("›", *draft ? draft : "Ask Codex to do anything");
        printf("\r\n  %s\r\n  ? for shortcuts", session);
    }
    fflush(stdout);
}
int main(int argc, char **argv) {
    char self[4096], status[512] = "";
    unsigned size = sizeof self;
    if (_NSGetExecutablePath(self, &size)) return 3;
    char *name = strrchr(self, '/');
    agy = !strcmp(name + 1, "antigravity");
    *name = 0;
    strcpy(dir, self);
    snprintf(session, sizeof session, "5ff81175-e76b-412f-9549-%012d", getpid());
    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "--version")) {
            usleep(400000); /* long enough to be seen running, as the real one is */
            puts(agy ? "1.5.22" : "codex-cli 0.177.3");
            return 0;
        }
        /* the status row the launcher asked for: "... s/^/team-agent-seat <server> session=/ ..." */
        char *seat = strstr(argv[i], "team-agent-seat ");
        if (seat) snprintf(status, sizeof status, "%.*s%s", (int)(strstr(seat, "session=") - seat) + 8, seat, session);
    }
    if (argc > 1 && !strcmp(argv[1], "models")) {
        puts("Fetching available models...\ngemini-helium-high\tGemini Helium (High)");
        return 0;
    }
    if (argc > 2 && !strcmp(argv[1], "debug")) {
        puts("{\"models\":[{\"slug\":\"gpt-6.3-astra\",\"visibility\":\"list\",\"supported_reasoning_levels\":[{\"effort\":\"high\"}]}]}");
        return 0;
    }
    if (!isatty(0)) return 0;
    alarm(180); /* never outlives a test by much */
    struct termios raw;
    tcgetattr(0, &raw);
    cfmakeraw(&raw);
    tcsetattr(0, TCSANOW, &raw);
    long exit_ms = 0;
    FILE *in = beside("exit_ms", "r");
    if (!in || fscanf(in, "%ld", &exit_ms) != 1) return 4;
    fclose(in);
    static char pending[1 << 16];
    size_t held = 0;
    int pasting = 0, shown = 0;
    long long leave = 0;
    for (;;) {
        struct winsize window;
        ioctl(0, TIOCGWINSZ, &window);
        cols = window.ws_col;
        if (cols != shown) { draw(status); shown = cols; }
        if (leave && now() >= leave) return 0;
        struct pollfd ready = {0, POLLIN, 0};
        if (poll(&ready, 1, 50) <= 0) continue;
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
                if (leave || !length) continue;
                if (!strcmp(draft, "/exit")) {
                    leave = exit_ms < 0 ? 1LL << 60 : now() + exit_ms;
                    continue;
                }
                FILE *out = beside("submitted", "a");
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
        draw(status);
    }
}
"##;

#[derive(Clone, Copy)]
enum Cli {
    Agy,
    Codex,
}

struct Lab {
    ws: TestWorkspace,
    path: String,
}

impl Lab {
    /// A started team of two seats. The CLI ends exit_ms after "/exit" (-1: never).
    fn start(tag: &str, cli: Cli, exit_ms: i64) -> Self {
        let ws = TestWorkspace::new(tag).with_owned_caller();
        let lab = Self { path: std::env::var("PATH").unwrap(), ws };
        let (bin, spec) = (lab.dir("bin"), lab.dir("spec"));
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(spec.join("agents")).unwrap();
        let (provider, model, image) = match cli {
            Cli::Agy => ("agy", "gemini-helium-high", "antigravity"),
            Cli::Codex => ("codex", "gpt-6.3-astra", "codex"),
        };
        fs::write(bin.join("cli.c"), CLI).unwrap();
        let built = Command::new("cc").arg(format!("-DHINT={HINT:?}")).arg("-o").arg(bin.join(image)).arg(bin.join("cli.c")).output().unwrap();
        assert!(built.status.success(), "fixture: {}", String::from_utf8_lossy(&built.stderr));
        fs::write(bin.join("exit_ms"), exit_ms.to_string()).unwrap();
        if let Cli::Agy = cli {
            fs::write(bin.join("agy"), format!("#!/bin/sh\nexec '{}' \"$@\"\n", bin.join(image).display())).unwrap();
            fs::set_permissions(bin.join("agy"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(spec.join("TEAM.md"), format!("---\nname: {TEAM}\nobjective: \"Probe.\"\ndisplay_backend: none\nprovider: {provider}\ndangerously_skip_permissions: true\nauth_mode: subscription\n---\n\nReport results.\n")).unwrap();
        for seat in [SEAT, PEER] {
            fs::write(spec.join(format!("agents/{seat}.md")), format!("---\nname: {seat}\nrole: \"Execute the assigned tasks.\"\nprovider: {provider}\nmodel: {model}\ndangerously_skip_permissions: true\ntools:\n  - mcp_team\n---\n\n# Role\n")).unwrap();
        }
        let lab = Self { path: format!("{}:{}", bin.display(), lab.path), ..lab };
        let started = lab.run(&["start", "--from", spec.to_str().unwrap(), "--workspace", lab.root(), "--team", TEAM, "--json"]);
        assert_eq!(started.exit_code, 0, "fixture: start: {}{}", started.stdout, started.stderr);
        assert_eq!(lab.row()["status"], "running", "fixture: {}", lab.row());
        lab
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.ws.caller.as_ref().unwrap().root().join(format!("m57-{name}"))
    }

    fn root(&self) -> &str {
        self.ws.path().to_str().unwrap()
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

    fn row(&self) -> Value {
        self.ws.read_state()["teams"][TEAM]["agents"][SEAT].clone()
    }

    fn pid(&self) -> u32 {
        self.row()["pane_pid"].as_u64().expect("fixture: the seat's process") as u32
    }

    /// The seat's own tmux pane, as a person at the terminal has it.
    fn tmux(&self, args: &[&str]) -> String {
        let row = self.row();
        let (socket, pane) = (row["native_endpoint"].as_str().unwrap(), row["native_pane"].as_str().unwrap());
        let out = Command::new("tmux").args(["-S", socket, args[0], "-t", pane]).args(&args[1..]).output().unwrap();
        assert!(out.status.success(), "fixture: tmux {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn screen(&self) -> String {
        self.tmux(&["capture-pane", "-p"])
    }

    #[track_caller]
    fn shows(&self, text: &str) {
        wait_for_or_panic(&format!("the seat to show {text:?}"), || self.screen().contains(text), Duration::from_secs(10));
    }

    fn narrow(&self) {
        self.tmux(&["resize-window", "-x", NARROW]);
        self.shows("\n> Auto mode: edits & safe commands auto-approved (shift+tab ...\n");
    }

    fn submitted(&self) -> String {
        fs::read_to_string(self.dir("bin").join("submitted")).unwrap_or_default()
    }

    fn send(&self, text: &str) -> TaResult {
        self.run(&["send", SEAT, text, "--workspace", self.root(), "--team", TEAM, "--json"])
    }

    fn stop(&self) -> TaResult {
        self.run(&["stop", SEAT, "--workspace", self.root(), "--team", TEAM, "--json"])
    }

    fn doctor(&self) -> Value {
        self.run(&["doctor", "--workspace", self.root(), "--team", TEAM, "--json"]).json()
    }

    /// What doctor says about the seats.
    fn seats(&self) -> String {
        let doctor = self.doctor();
        let link = doctor["links"].as_array().unwrap().iter().find(|link| link["link"] == "seats").unwrap();
        link["message"].as_str().unwrap().to_owned()
    }

    fn status(&self) -> String {
        let out = self.run(&["status", "--workspace", self.root(), "--team", TEAM, "--json"]).json();
        let node = out["nodes"].as_array().unwrap().iter().find(|node| node["name"] == SEAT).unwrap();
        node["runtime_status"].as_str().unwrap().to_owned()
    }

    /// The seat reads as stopped everywhere, and doctor has nothing to repair in it.
    #[track_caller]
    fn assert_ended(&self) {
        let (status, seats, next) = (self.status(), self.seats(), self.doctor()["next_action"].to_string());
        assert!(!seats.contains(SEAT) && !next.contains(SEAT), "status {status}; doctor {seats}; next {next}");
        assert_eq!(status, "stopped", "doctor {seats}; next {next}");
    }

    #[track_caller]
    fn assert_sent(&self, text: &str) {
        let out = self.send(text);
        assert_eq!(out.exit_code, 0, "send: {}{}\n{}", out.stdout, out.stderr, self.screen());
        assert_eq!(self.submitted().matches(text).count(), 1, "submitted once: {:?}", self.submitted());
    }

    #[track_caller]
    fn assert_stops(&self) {
        let pid = self.pid();
        let out = self.stop();
        assert_eq!(out.exit_code, 0, "stop: {}{}", out.stdout, out.stderr);
        assert!(!pid_is_running(pid), "the CLI outlived a successful stop");
        assert_eq!(self.row()["status"], "stopped", "{}", self.row());
    }
}

#[test]
fn an_untouched_agy_in_a_narrow_pane_takes_a_send() {
    let lab = Lab::start("m57-send", Cli::Agy, 0);
    lab.narrow();
    lab.assert_sent("first task");
}

#[test]
fn an_untouched_agy_in_a_narrow_pane_stops() {
    let lab = Lab::start("m57-stop", Cli::Agy, 0);
    lab.narrow();
    lab.assert_stops();
}

/// The exit was accepted, so once the CLI is gone the seat is stopped, not a fault to restart. What
/// the stop itself answers is left open: it may wait longer, or be settled afterwards.
#[test]
fn a_codex_that_exits_after_the_stop_budget_ends_as_stopped() {
    let lab = Lab::start("m57-late", Cli::Codex, 24_000);
    let pid = lab.pid();
    lab.stop();
    wait_for_or_panic("the late exit", || !pid_is_running(pid), Duration::from_secs(40));
    lab.assert_ended();
}

/// Doctor's "pane missing", with its advice to restart, is about a pane that is gone.
#[test]
fn a_codex_still_running_after_a_failed_stop_is_not_called_missing() {
    let lab = Lab::start("m57-alive", Cli::Codex, -1);
    let pid = lab.pid();
    lab.stop();
    let seats = lab.seats();
    assert!(pid_is_running(pid) && lab.screen().contains("› /exit"), "fixture: {}", lab.screen());
    assert!(!seats.contains("worker: pane missing"), "{seats}");
}

#[test]
fn control_an_untouched_agy_in_a_wide_pane_takes_a_send_and_stops() {
    let lab = Lab::start("m57-wide", Cli::Agy, 0);
    lab.shows(HINT);
    lab.assert_sent("first task");
    lab.assert_stops();
}

/// Somebody's unsent words are never submitted, added to or discarded, whatever they look like.
#[test]
fn control_a_draft_in_a_narrow_agy_is_kept() {
    for (tag, draft) in [("m57-draft", "please keep this"), ("m57-dots", "Auto mode: explain what it approves...")] {
        let lab = Lab::start(tag, Cli::Agy, 0);
        lab.narrow();
        lab.tmux(&["send-keys", "-l", draft]);
        lab.shows(&format!("\n> {draft}\n"));
        let sent = lab.send("first task");
        assert_eq!(sent.exit_code, 1, "{draft:?}: {}{}", sent.stdout, sent.stderr);
        assert!(sent.stdout.contains("ComposerContainsPaste"), "{draft:?}: {}{}", sent.stdout, sent.stderr);
        let stopped = lab.stop();
        assert_eq!(stopped.exit_code, 1, "{draft:?}: {}{}", stopped.stdout, stopped.stderr);
        assert!(pid_is_running(lab.pid()), "{draft:?}: the CLI was ended with a draft in it");
        assert_eq!((lab.screen().contains(&format!("\n> {draft}\n")), lab.submitted()), (true, String::new()), "{draft:?}: {}", lab.screen());
    }
}

#[test]
fn control_a_codex_that_exits_within_the_stop_budget_stops() {
    let lab = Lab::start("m57-slow", Cli::Codex, 6_000);
    lab.assert_stops();
    lab.assert_ended();
}

/// A refused stop is not evidence: a CLI that is still running is never reported stopped.
#[test]
fn control_a_codex_that_ignores_exit_is_not_reported_stopped() {
    let lab = Lab::start("m57-stuck", Cli::Codex, -1);
    assert!(!lab.seats().contains("missing"), "fixture: {}", lab.doctor());
    let out = lab.stop();
    assert_ne!(out.exit_code, 0, "{}{}", out.stdout, out.stderr);
    assert!(pid_is_running(lab.pid()));
    assert_ne!(lab.row()["status"], "stopped", "{}", lab.row());
    assert_ne!(lab.status(), "stopped");
}
