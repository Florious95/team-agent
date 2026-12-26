//! M68 · native launch arguments at the contract crate's public API: the owned agy agent composed
//! from the user's own `--agent X`, and where the relay workers put `Session.arguments`.
//! Fixtures only: no provider, model or credential.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
mod support;
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt, path::{Path, PathBuf}, time::Duration};
use team_agent_contract::contract::{descriptor::*, hooks::*, plan::*, session::*, types::*};
use team_agent_contract::host::{command::*, digest, process::resolve_cwd};
use team_agent_contract::providers::agy::{
    agent_name, catalog::parse_catalog, native::{probe_launcher, probe_runtime}, read_agent, server_name, AgentSource,
    AgyAdapter, McpStdio, AGY_DESCRIPTOR, CATALOG_SOURCE, ID, PROFILES,
};
use team_agent_contract::providers::{structured_leaf, Session, Tools};

const SID: &str = "239067d5-7e8b-444e-8a1c-c7175b77b2be";
const PROMPT: &str = "# Team Agent instruction layer: Role\nROLE-MARKER\n\nTEAM";
const BODY: &str = "Core engineering only.\n\n  Keep   this spacing: \"as is\".\n";
/// Shaped like a real user agent, including the unquoted colon in its description.
const FRONT: &str = "name: core\ndescription: Minimal main agent: core thinking only.\nmainAgent: true\nsubagent: false\nexcludeDefaultComponents: true\nhooks: [../session/hooks.json]\nplugins: [../extra]\ntools: [read_file, send_message]";

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

struct Lab { sandbox: support::Sandbox, project: PathBuf, home: PathBuf }

impl Lab {
    fn new() -> Self {
        let sandbox = support::Sandbox::new();
        let parent = sandbox.parent.canonicalize().unwrap();
        let lab = Self { project: parent.join("project"), home: parent.join("home"), sandbox };
        for dir in [&lab.project, &lab.home, &lab.sandbox.root] { fs::create_dir_all(dir).unwrap(); }
        lab
    }
    fn local(&self, name: &str) -> PathBuf { self.project.join(format!(".agents/agents/{name}.md")) }
    fn global(&self, name: &str) -> PathBuf { self.home.join(format!(".gemini/config/agents/{name}.md")) }
    /// The project agent, with the files its relative paths name.
    fn core(&self, front: &str) -> PathBuf {
        write(&self.project.join(".agents/session/hooks.json"), "{}");
        write(&self.project.join(".agents/extra/plugin.json"), "{\"name\":\"extra\"}");
        let path = self.local("core");
        write(&path, &format!("---\n{front}\n---\n{BODY}"));
        path
    }
    fn read(&self, name: &str) -> Result<AgentSource, String> { read_agent(name, &self.project, &self.home) }
}

fn bounds() -> ReadBounds { ReadBounds { deadline: Duration::from_secs(10), max_output_bytes: 65536 } }

/// The leaf planned over a small native image behind an `agy` wrapper, fresh or resumed.
fn plan(lab: &Lab, agent: Option<AgentSource>, resume: bool) -> (AgyAdapter, LaunchRequest, LaunchPlan) {
    let image = lab.sandbox.parent.join("app/antigravity");
    if !image.exists() {
        write(&image.with_extension("rs"), r#"fn main() { std::thread::sleep(std::time::Duration::from_millis(400)); println!("1.5.22"); }"#);
        assert!(std::process::Command::new("rustc").arg(image.with_extension("rs")).arg("-o").arg(&image).status().unwrap().success());
    }
    let bin = lab.sandbox.parent.join("bin");
    write(&bin.join("agy"), &format!("#!/bin/sh\nexec '{}' \"$@\"\n", image.display()));
    fs::set_permissions(bin.join("agy"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let command = PublicCommand::resolve("agy", &path).unwrap();
    let metadata = probe_launcher(&command, &mut RealCommandRunner::default(), bounds()).unwrap();
    let mut runtime = probe_runtime(&command, &lab.sandbox.parent, &mut RealCommandRunner::default(), bounds()).unwrap();
    runtime.native.platform = Platform::MacOs;
    let catalog = runtime.bind_catalog(&CatalogObservation { provider: ProviderId::new(ID).unwrap(), native: metadata,
        schema: CATALOG_SOURCE.schema.into(), models: parse_catalog(b"gemini-helium-low\tGemini Helium (Low)\n").unwrap() }).unwrap();
    let mcp = McpStdio { executable: "/fake/candidate".into(), arguments: vec!["contract-mcp".into()], environment: BTreeMap::new() };
    let mut adapter = AgyAdapter::new(mcp).unwrap().with_runtime(runtime.clone()).with_project(lab.project.clone()).unwrap();
    if let Some(agent) = agent { adapter = adapter.with_agent(agent).unwrap(); }
    let mut r = support::request(&lab.sandbox.root, "worker");
    r.provider = ID.into(); r.native = runtime.native.clone(); r.input_profile = Some(PROFILES[0].id.into());
    r.paths.cwd = resolve_cwd(&lab.project).unwrap(); r.paths.launcher = runtime.launcher(); r.paths.executable = runtime.engine.clone();
    r.paths.candidate = "/fake/candidate".into(); r.model = Some("gemini-helium-low".into()); r.prompt = Some(PROMPT.into()); r.bypass = true;
    if resume {
        let source = r.identity.clone();
        let binding = ResumeBinding { provider: ProviderId::new(ID).unwrap(), native_session: NativeSessionId::new(SID).unwrap(),
            storage: SessionStorage::Local, cwd: r.paths.cwd.clone(), native: r.native.clone(), source: source.clone(),
            origin: CaptureOrigin::CurrentNativeSession, evidence_kind: r.evidence_kind, evidence_sha256: digest(b"status row"), backing: None };
        r.operation = Operation::Resume; r.identity.generation = Generation(2);
        r.resume = Some(ResumeRequest { binding, expected_source: source });
    }
    let resolved = resolve_launch(&AGY_DESCRIPTOR, &adapter.hooks(), &r, Some(&catalog)).unwrap();
    let plan = adapter.plan(&resolved).unwrap();
    validate_launch_plan(&AGY_DESCRIPTOR, &resolved, &plan).unwrap();
    (adapter, r, plan)
}

/// The one agent file of a plan, split into its front matter lines and its body.
fn agent_file(plan: &LaunchPlan) -> (Vec<String>, String) {
    let file = plan.materialization.iter().find(|m| m.kind == ResourceKind::AgentConfig).expect("agent file");
    let text = String::from_utf8(file.contents.clone()).unwrap();
    let (front, body) = text.strip_prefix("---\n").and_then(|rest| rest.split_once("\n---\n")).expect("closed front matter");
    (front.lines().map(String::from).collect(), body.into())
}

fn note(r: &LaunchRequest) -> String {
    let server = server_name(&r.identity);
    format!("Team messages use only the MCP server {}_{server}: call its send_message tool (arguments to and content). A built-in send_message that takes a conversation ID as its recipient is not the team tool; never use it for team messages. Only if this turn's tools give you no way to call that MCP server, use run_command in the workspace to run team-agent send <recipient> --stdin with the message on standard input. Never use the CLI after attempting the MCP call for that message, even on failure or uncertainty.", server.replace('_', "-"))
}

fn top_level(front: &[String], key: &str) -> usize { front.iter().filter(|line| line.starts_with(&format!("{key}:"))).count() }

// ---- agy: which file is X

#[test]
fn the_project_agent_wins_over_the_users_and_is_read_only() {
    let lab = Lab::new();
    write(&lab.global("core"), "---\nname: core\n---\nglobal\n");
    let found = lab.read("core").unwrap();
    assert_eq!((found.name.as_str(), &found.path), ("core", &lab.global("core")));
    let path = lab.core(FRONT);
    let before = fs::read(&path).unwrap();
    let found = lab.read("core").unwrap();
    assert_eq!(found.path, path);
    assert_eq!(AsRef::<[u8]>::as_ref(&found.contents), before, "the bytes as they are on disk");
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn an_agent_without_a_usable_file_is_refused_by_name() {
    let lab = Lab::new();
    let text = lab.read("core").err().expect("missing");
    assert_eq!(text, format!("agy agent \"core\" not found in {}/.agents/agents or ~/.gemini/config/agents", lab.project.display()));
    // A name can never leave the two folders or look like a flag.
    write(&lab.project.join(".agents/outside.md"), "---\nname: outside\n---\nx\n");
    for name in ["", ".", "..", ".hidden", "-x", "../outside", "a/b", "a b", "a\0b", "核心"] {
        assert!(lab.read(name).is_err(), "{name:?}");
    }
    for name in ["core", "Core_2.x-y"] {
        write(&lab.local(name), "---\nname: a\n---\nok\n");
        assert!(lab.read(name).is_ok(), "{name}");
    }
}

#[test]
fn a_file_agy_could_not_have_meant_is_refused() {
    let big = format!("---\nname: core\n---\n{}", "x".repeat(1024 * 1024));
    for (why, bytes) in [
        ("no front matter", b"just text\n".to_vec()),
        ("unclosed front matter", b"---\nname: core\nbody\n".to_vec()),
        ("repeated key", b"---\nname: core\ntools: [read_file]\ntools: [run_command]\n---\nx\n".to_vec()),
        ("not UTF-8", b"---\nname: core\n---\n\xff\xfe\n".to_vec()),
        ("over 1 MiB", big.into_bytes()),
        ("missing hook", b"---\nname: core\nhooks: [../absent/hooks.json]\n---\nx\n".to_vec()),
        ("missing plugin", b"---\nname: core\nplugins: [../absent]\n---\nx\n".to_vec()),
    ] {
        let lab = Lab::new();
        write(&lab.local("core"), "");
        fs::write(lab.local("core"), bytes).unwrap();
        // A broken project file is not skipped in favour of the user's.
        write(&lab.global("core"), "---\nname: core\n---\nglobal\n");
        match lab.read("core") {
            Err(text) => assert!(text.contains("core.md"), "{why}: the file is named: {text}"),
            Ok(source) => {
                let mcp = McpStdio { executable: "/fake/candidate".into(), arguments: vec![], environment: BTreeMap::new() };
                assert!(AgyAdapter::new(mcp).unwrap().with_agent(source).is_err(), "{why}");
            }
        }
    }
    let lab = Lab::new();
    fs::create_dir_all(lab.local("core")).unwrap();
    assert!(lab.read("core").is_err(), "a folder is not an agent file");
}

// ---- agy: the composed file

#[test]
fn the_owned_agent_keeps_the_users_settings_and_adds_only_the_team() {
    let lab = Lab::new();
    let path = lab.core(FRONT);
    let before = fs::read(&path).unwrap();
    let (_, r, plan) = plan(&lab, Some(lab.read("core").unwrap()), false);
    let (front, body) = agent_file(&plan);
    let owned = agent_name(&r.identity);
    for line in [format!("name: {owned}").as_str(), "description: Team Agent owned teammate", "mainAgent: true", "subagent: false",
        "excludeDefaultComponents: true", "tools: [read_file, send_message]"] {
        assert!(front.iter().any(|l| l == line), "{line} not in {front:?}");
    }
    for key in ["name", "description", "hooks", "plugins", "tools"] { assert_eq!(top_level(&front, key), 1, "{key}: {front:?}"); }
    let text = front.join("\n");
    assert!(!text.contains("name: core") && !text.contains("Minimal main agent"), "never posing as the user's agent: {text}");
    // Paths relative to X's folder still reach the same files from the private folder.
    let agents = lab.project.join(".agents");
    for target in [agents.join("session/hooks.json"), agents.join("extra")] {
        assert!(text.contains(target.to_str().unwrap()), "{target:?} not in {text}");
    }
    let plugin = server_name(&r.identity).replace('_', "-");
    assert!(text.contains(&format!("../../{plugin}")), "the team plugin is added: {text}");
    assert!(!text.contains("../session") && !text.contains("../extra"), "{text}");
    let rest = body.strip_prefix(&format!("{}\n\n{BODY}", note(&r))).unwrap_or_else(|| panic!("note, blank line, the user's text: {body}"));
    let gap = rest.strip_suffix(PROMPT).unwrap_or_else(|| panic!("the role and team prompt come last: {body}"));
    assert!(!gap.is_empty() && gap.chars().all(|c| c == '\n'), "only a blank line between them: {gap:?}");
    assert_eq!(body.matches("ROLE-MARKER").count(), 1);
    assert_eq!(fs::read(&path).unwrap(), before, "the user's file is never written");
}

#[test]
fn an_agent_without_tools_is_not_given_any() {
    let lab = Lab::new();
    lab.core("name: core\nmainAgent: true");
    let (_, r, plan) = plan(&lab, Some(lab.read("core").unwrap()), false);
    let (front, _) = agent_file(&plan);
    assert_eq!(top_level(&front, "tools"), 0, "{front:?}");
    let plugin = server_name(&r.identity).replace('_', "-");
    assert!(front.join("\n").contains(&format!("../../{plugin}")), "{front:?}");
}

#[test]
fn a_block_value_is_copied_line_for_line() {
    let lab = Lab::new();
    let block = "mcpServers:\n  mine:\n    command: my-server\n    args: [\"a b\", \"--x\"]";
    lab.core(&format!("name: core\n{block}\nmainAgent: true"));
    let (_, _, plan) = plan(&lab, Some(lab.read("core").unwrap()), false);
    let (front, _) = agent_file(&plan);
    assert!(front.join("\n").contains(block), "{front:?}");
}

#[test]
fn fresh_and_resumed_seats_name_only_the_owned_agent() {
    let lab = Lab::new();
    lab.core(FRONT);
    for resume in [false, true] {
        let (_, r, composed) = plan(&lab, Some(lab.read("core").unwrap()), resume);
        let args: Vec<_> = composed.arguments.iter().map(|a| a.to_str().unwrap().to_owned()).collect();
        assert_eq!(args.iter().filter(|a| a.starts_with("--agent")).count(), 1, "{args:?}");
        assert_eq!(args[args.iter().position(|a| a == "--agent").unwrap() + 1], agent_name(&r.identity));
        assert!(!args.iter().any(|a| a == "core"), "{args:?}");
        assert_eq!(args.iter().any(|a| *a == format!("--conversation={SID}")), resume, "{args:?}");
        assert_eq!(composed.materialization.len(), 3);
        // Apart from the agent file's text, a composed seat is the ordinary seat.
        let (_, _, ordinary) = plan(&lab, None, resume);
        assert_eq!(composed.arguments, ordinary.arguments);
        for (a, b) in composed.materialization.iter().zip(&ordinary.materialization) {
            assert_eq!((&a.path, a.kind, &a.owner), (&b.path, b.kind, &b.owner));
            assert_eq!(a.contents == b.contents, a.kind != ResourceKind::AgentConfig, "{:?}", a.path);
        }
    }
}

/// Stops at the first write: reaching it means the files were admitted.
struct FirstWrite(bool);
impl OwnedIo for FirstWrite {
    fn create_exclusive(&mut self, _: &OwnedResourceRequest) -> Result<OwnedResourceReceipt, PartialFailure> {
        self.0 = true;
        Err(PartialFailure { error: ContractError::Invalid("first write"), receipt: MaterializeReceipt { resources: vec![] } })
    }
    fn read_bound_session(&mut self, _: &ResumeBinding, _: ReadBounds) -> Result<ReadOutput, ReadFailure> { unreachable!() }
    fn validate_configuration(&mut self, _: &OwnedValidationRequest) -> Result<ReadOutput, ReadFailure> { unreachable!() }
}

#[test]
fn only_the_exact_composed_files_may_be_written() {
    let lab = Lab::new();
    let path = lab.core(FRONT);
    let (adapter, _, plan) = plan(&lab, Some(lab.read("core").unwrap()), false);
    // One reading serves planning and writing, whatever happens to X in between.
    fs::write(&path, "changed").unwrap();
    let admitted = |files: &[OwnedResourceRequest]| { let mut io = FirstWrite(false); let _ = adapter.materialize(files, &mut io); io.0 };
    assert!(admitted(&plan.materialization), "the planned files");
    for (from, to) in [("excludeDefaultComponents: true", "excludeDefaultComponents: false"), ("Team messages use only", "Team messages may use"),
        ("Core engineering only.", "Anything at all.")] {
        let mut files: Vec<_> = plan.materialization.clone();
        let agent = files.iter_mut().find(|m| m.kind == ResourceKind::AgentConfig).unwrap();
        let text = String::from_utf8(agent.contents.clone()).unwrap();
        assert!(text.contains(from), "{text}");
        agent.contents = text.replace(from, to).into_bytes();
        assert!(!admitted(&files), "{from:?} was changed after planning");
    }
}

// ---- relay workers: Session.arguments

const EXTRA: [&str; 4] = ["--m68-flag", "two words", "--m68-flag", "{workspace}"];

fn session(arguments: &[&str], resume: Option<&str>) -> Session {
    Session {
        cwd: "/work/project".into(),
        tools: Tools { executable: "/opt/ta/team-agent".into(), arguments: ["contract-mcp", "--workspace", "/work/project", "--team", "current",
            "--seat", "worker", "--instance", "instance-a", "--generation", "1"].map(String::from).to_vec(), environment: BTreeMap::new() },
        model: "m1".into(),
        effort: None,
        prompt: "STANDING DUTY".into(),
        bypass: true,
        resume: resume.map(Into::into),
        arguments: arguments.iter().map(|a| (*a).into()).collect(),
    }
}

#[test]
fn session_arguments_are_passed_once_and_a_protocol_word_stays_last() {
    for (id, last) in [("grok_acp", Some("stdio")), ("cursor_acp", Some("acp")), ("claude_stream", None)] {
        let launch = structured_leaf(id).unwrap().launch.require(id).unwrap();
        for resume in [None, Some(SID)] {
            let argv = |extra: &[&str]| (launch.invocation)(&session(extra, resume)).unwrap().arguments;
            let mut expected = argv(&[]);
            let at = expected.len() - usize::from(last.is_some());
            assert!(last.is_none_or(|word| expected[at] == word), "{id}: {expected:?}");
            expected.splice(at..at, EXTRA.map(String::from));
            assert_eq!(argv(&EXTRA), expected, "{id} resume={resume:?}");
        }
    }
}

#[test]
fn an_empty_list_leaves_the_grant_as_older_seats_wrote_it() {
    let saved = serde_json::to_value(session(&[], None)).unwrap();
    assert!(saved.get("arguments").is_none(), "{saved}");
    let old: Session = serde_json::from_value(saved).unwrap();
    assert!(old.arguments.is_empty());
    let full: Value = serde_json::to_value(session(&EXTRA, None)).unwrap();
    assert_eq!(full["arguments"], json!(EXTRA));
    assert_eq!(serde_json::from_value::<Session>(full).unwrap().arguments, EXTRA);
}
