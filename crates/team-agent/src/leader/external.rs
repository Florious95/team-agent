//! Pair an already-running conversation, never its GUI or the shell's environment.
use super::{persist, process};
use crate::structured::{self, identity::peer, protocol};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const UNVERIFIED: &str = "external conversation not verified";

fn path<'a>(v: &'a Value, key: &str) -> Result<&'a Path, String> {
    v[key]
        .as_str()
        .map(Path::new)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| UNVERIFIED.into())
}

fn private(path: &Path, mode: u32) -> Result<fs::Metadata, String> {
    let m = fs::symlink_metadata(path).map_err(|_| UNVERIFIED)?;
    if m.mode() & 0o7777 != mode || m.uid() != unsafe { libc::geteuid() } {
        return Err(UNVERIFIED.into());
    }
    Ok(m)
}

fn bridge_stamp(socket: &Path) -> Result<Value, String> {
    let dir = socket.parent().ok_or(UNVERIFIED)?;
    if !private(dir, 0o700)?.is_dir() || dir.canonicalize().ok().as_deref() != Some(dir) {
        return Err("unsafe bridge directory".into());
    }
    let m = private(socket, 0o600)?;
    if !m.file_type().is_socket() {
        return Err("invalid bridge socket".into());
    }
    Ok(json!([m.dev(), m.ino()]))
}

fn bridge(r: &Value, op: &str, body: Value) -> Result<Value, String> {
    let socket = path(&r["external"], "socket")?;
    if bridge_stamp(socket)? != r["external"]["stamp"] {
        return Err("bridge socket replaced".into());
    }
    let stream = UnixStream::connect(socket).map_err(|_| "bridge unavailable")?;
    bridge_request(r, stream, op, body)
}

fn bridge_request(
    r: &Value,
    mut stream: UnixStream,
    op: &str,
    body: Value,
) -> Result<Value, String> {
    let ext = &r["external"];
    let socket = path(ext, "socket")?;
    let dir = socket.parent().ok_or(UNVERIFIED)?;
    let pid = peer(&stream)?;
    if process::pid(r) != Some(pid)
        || process::alive(r) != Some(true)
        || bridge_stamp(socket)? != ext["stamp"]
    {
        return Err("bridge peer or socket identity changed".into());
    }
    stream
        .set_read_timeout(Some(structured::TIMEOUT))
        .map_err(|_| UNVERIFIED)?;
    stream
        .set_write_timeout(Some(structured::TIMEOUT))
        .map_err(|_| UNVERIFIED)?;
    let token = dir.join("key");
    let m = private(&token, 0o600)?;
    if m.len() != 64 || !m.is_file() || m.nlink() != 1 {
        return Err(UNVERIFIED.into());
    }
    let nonce = structured::nonce()?;
    let request = json!({"v":1,"rid":nonce,"op":op,"key":fs::read_to_string(token).map_err(|_|UNVERIFIED)?,
        "pid":pid,"cwd":r["workspace"],"session":ext["session"],"body":body});
    protocol::send(&mut stream, &request)?;
    let reply = protocol::read(&mut BufReader::new(stream), 65536)?;
    if reply["rid"] != nonce
        || reply["v"] != 1
        || reply["pid"] != pid
        || (op == "probe" && reply["disposition"] != "observed")
        || reply["cwd"] != r["workspace"]
        || reply["session"].as_str().is_none_or(|s| s.is_empty())
        || (!ext["session"].is_null() && reply["session"] != ext["session"])
        || process::alive(r) != Some(true)
        || bridge_stamp(socket)? != ext["stamp"]
    {
        return Err(UNVERIFIED.into());
    }
    Ok(reply)
}

fn rollout(home: &Path, id: &str) -> Result<PathBuf, String> {
    if id.len() != 36 || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Err(UNVERIFIED.into());
    }
    // Only the native session tree, never configuration or credentials.
    let mut dirs = vec![home.join("sessions")];
    let mut found = None;
    for depth in 0..4 {
        let mut next = Vec::new();
        for dir in dirs {
            if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            for entry in fs::read_dir(&dir).map_err(|_| UNVERIFIED)?.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if depth < 3 && name.bytes().all(|c| c.is_ascii_digit()) {
                    next.push(entry.path())
                }
                if depth == 3
                    && name.starts_with("rollout-")
                    && name.ends_with(&format!("-{id}.jsonl"))
                    && found.replace(entry.path()).is_some()
                {
                    return Err(UNVERIFIED.into());
                }
            }
        }
        dirs = next;
    }
    found.ok_or_else(|| "thread rollout not found in CODEX_HOME".into())
}

fn workspace_matches(value: &str, workspace: &Path) -> bool {
    let path = Path::new(value);
    path.is_absolute() && path.canonicalize().ok().as_deref() == Some(workspace)
}

// A shell may exec the CLI in place, consuming output redirects. In that
// case compare this process's entire argv, allowing only literal trailing
// redirects. Pipelines and compound scripts need the exact shell -c text.
fn direct_invocation(cmd: &str) -> bool {
    static OUTPUT: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:(?:[ \t]+[12]|[ \t]*&?)>>?[ \t]*", // optional fd, > or >>
            r#"(?:&[12]|[-a-zA-Z0-9_./]+|'[^'\n]+'|"[^"$\\\n`]+")"#, // fd or literal file
            r")+[ \t]*\z",
        ))
        .ok()
    });
    let cmd = cmd.trim();
    if cmd.contains(['\r', '\n']) {
        return false;
    }
    let command = OUTPUT
        .as_ref()
        .and_then(|re| re.find(cmd))
        .map_or(cmd, |m| &cmd[..m.start()]);
    let mut words = command.split_whitespace();
    let mut args = std::env::args_os();
    let (Some(program), Some(actual)) = (words.next(), args.next()) else {
        return false;
    };
    crate::platform::argv::is_team_agent_argv0(program) && actual == program && words.eq(args)
}

fn codex(r: &Value, chain: Option<&[u32]>) -> Result<(), String> {
    let workspace = path(r, "workspace")?;
    let ext = &r["external"];
    let home = path(ext, "home")?;
    let log = path(ext, "rollout")?;
    let meta = fs::symlink_metadata(log).map_err(|_| "thread rollout unavailable")?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.nlink() != 1
        || log.canonicalize().ok().as_deref() != Some(log)
        || !log.starts_with(home.join("sessions"))
        || ext["stamp"] != json!([meta.dev(), meta.ino()])
    {
        return Err("thread rollout ownership or identity changed".into());
    }
    let file = fs::File::open(log).map_err(|_| "cannot open thread rollout")?;
    let mut reader = BufReader::new(file);
    let header =
        protocol::read(&mut reader, protocol::MAX).map_err(|_| "invalid thread rollout header")?;
    if header["type"] != "session_meta" || header["payload"]["id"] != ext["session"] {
        return Err("rollout thread mismatch".into());
    }
    // Codex preserves the lexical cwd (notably /tmp on macOS); the lease
    // stores the physical workspace. Compare both on the same basis.
    if !header["payload"]["cwd"]
        .as_str()
        .is_some_and(|cwd| workspace_matches(cwd, workspace))
    {
        return Err("rollout workspace mismatch".into());
    }
    if let Some(remote) = ext["remote"].as_str() {
        let (actual, proof) = crate::codex_app_server::inspect_endpoint(
            remote,
            ext["session"].as_str().ok_or(UNVERIFIED)?,
        )
        .map_err(|e| e.to_string())?;
        if !workspace_matches(&actual.cwd, workspace) {
            return Err("remote thread workspace mismatch".into());
        }
        if ext["remote_proof"] != proof || actual.session_id != ext["native_session"] {
            return Err("remote peer or native session changed".into());
        }
    }
    let Some(chain) = chain else { return Ok(()) };
    if std::env::var("CODEX_THREAD_ID").is_ok_and(|id| ext["session"] != id)
        || std::env::var_os("CODEX_HOME")
            .is_some_and(|h| Path::new(&h).canonicalize().ok().as_deref() != Some(home))
    {
        return Err("native thread or CODEX_HOME mismatch".into());
    }
    // MCP captures a single established lease only at startup. Every request
    // separately checks _meta.threadId against that unchanged binding.
    if chain
        .iter()
        .any(|p| crate::platform::argv::names_workspace_mcp_server(*p, workspace))
    {
        return Ok(());
    }
    // A multiplexed host alone cannot identify a caller. Match the actual
    // shell invocation to an outstanding native function call in this rollout.
    let pid = process::pid(r).ok_or(UNVERIFIED)?;
    let direct_child = chain.get(1) == Some(&pid);
    let args = chain
        .iter()
        .skip(1)
        .take_while(|p| **p != pid)
        .filter_map(|p| crate::platform::argv::argv_tokens(*p))
        .collect::<Vec<_>>();
    let mut outstanding = std::collections::HashSet::new();
    while !reader.fill_buf().map_err(|_| UNVERIFIED)?.is_empty() {
        let row = protocol::read(&mut reader, protocol::MAX)
            .map_err(|_| "invalid thread rollout entry")?;
        let p = &row["payload"];
        let Some(id) = p["call_id"].as_str() else {
            continue;
        };
        match p["type"].as_str() {
            Some("function_call") if p["name"] == "exec_command" => {
                let Ok(params) =
                    serde_json::from_str::<Value>(p["arguments"].as_str().unwrap_or(""))
                else {
                    continue;
                };
                if params["cmd"].as_str().is_some_and(|cmd| {
                    args.iter().any(|a| {
                        a.windows(2)
                            .any(|v| matches!(v[0].as_str(), "-c" | "-lc") && v[1] == cmd)
                    }) || direct_child && direct_invocation(cmd)
                }) {
                    outstanding.insert(id.to_owned());
                }
            }
            Some("function_call_output") => {
                outstanding.remove(id);
            }
            _ => {}
        }
    }
    if outstanding.len() != 1 {
        return Err("expected one outstanding exec_command matching this invocation".into());
    }
    Ok(())
}

pub(crate) fn probe(r: &Value) -> Result<(), String> {
    if process::alive(r) != Some(true) {
        return Err(UNVERIFIED.into());
    }
    match r["provider"].as_str() {
        Some("pi") => bridge(r, "probe", Value::Null).map(|_| ()),
        Some("codex") => codex(r, None),
        _ => Err(UNVERIFIED.into()),
    }
}

pub(crate) fn caller(r: &Value, chain: &[u32]) -> bool {
    process::pid(r).is_some_and(|pid| chain.contains(&pid))
        && process::alive(r) == Some(true)
        && if r["provider"] == "codex" {
            codex(r, Some(chain)).is_ok()
        } else {
            probe(r).is_ok()
        }
}

pub(crate) fn command(workspace: &Path, command: &str, args: &[String]) -> Result<(), String> {
    let route = match (command, args.first().map(String::as_str)) {
        ("pair-leader", Some("codex")) => "codex_queue",
        ("pair-leader", Some("pi")) if std::env::var_os("TEAM_AGENT_PI_BRIDGE").is_none() => {
            "pi_tmux_rpc"
        }
        ("pair-leader", Some("pi")) => "pi_bridge",
        _ => "external",
    };
    pair_command(workspace, command, args).map_err(|error| structured::route_error(route, error))
}

fn pair_command(workspace: &Path, command: &str, args: &[String]) -> Result<(), String> {
    let workspace = workspace.canonicalize().map_err(|_| UNVERIFIED)?;
    let workspace = workspace.as_path();
    let _guard = persist::reserve_leader_launch(workspace).map_err(|e| e.to_string())?;
    let mut iter = args.iter();
    let pair = command == "pair-leader";
    let provider = if pair {
        iter.next()
            .ok_or("pair-leader pi|codex [--team TEAM]")?
            .as_str()
    } else {
        ""
    };
    let (mut team, mut confirm, mut remote) = (None, false, None);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--team" if team.is_none() => team = Some(iter.next().ok_or(UNVERIFIED)?.as_str()),
            "--confirm" if pair && !confirm => confirm = true,
            "--remote" if provider == "codex" && remote.is_none() => {
                remote = Some(
                    iter.next()
                        .filter(|s| s.starts_with("unix:///"))
                        .ok_or(UNVERIFIED)?,
                )
            }
            _ => return Err("invalid pairing arguments".into()),
        }
    }
    let caller_identity = crate::state::caller::resolve(workspace).map_err(|_| UNVERIFIED)?;
    if caller_identity.member.is_some() {
        return Err("member cannot pair".into());
    }
    // Resolving the verified caller can renew a toggled Pi before this CAS.
    let before =
        persist::load_runtime_state_without_migrations(workspace).map_err(|e| e.to_string())?;
    let default = crate::state::projection::team_state_key(&before);
    let team = team.unwrap_or(&default);
    if team.is_empty()
        || team.len() > 128
        || !team
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
    {
        return Err(UNVERIFIED.into());
    }
    let old = process::previous(&before, team);
    let chain = crate::state::caller::ancestors();
    if !pair {
        let r = if old["status"] == "shutdown" && old["leader_receiver"].is_null() {
            &old["team_owner"]
        } else {
            &old["leader_receiver"]
        };
        if r["paired_pi_pane"] == true
            && caller_identity.leaders.iter().any(|b| {
                b.team == team && b.session.as_deref() == r["leader_session_uuid"].as_str()
            })
        {
            super::StateRepository::new(workspace)
                .save(
                    super::StateWriteIntent::ClearExactTeamOwnerAndReceiver {
                        team_key: team,
                        seed: &old["team_owner"],
                        expected_receiver: r,
                    },
                    &before,
                )
                .map_err(|e| e.to_string())?;
            super::registry::unregister_rpc(workspace, team, r)?;
            println!("{}", json!({"ok":true,"team":team,"status":"unpaired"}));
            return Ok(());
        }
        if r["host"] != "external" || !process::valid(old, team, r) || !caller(r, &chain) {
            return Err(UNVERIFIED.into());
        }
        super::release(workspace, team, r)?;
        println!("{}", json!({"ok":true,"team":team,"status":"unpaired"}));
        return Ok(());
    }
    if !confirm
        && super::super::super::lease::observed_bound_leader_live(old).map_err(|e| e.to_string())?
            != Some(false)
    {
        return Err("force_confirm_required".into());
    }
    if provider == "pi" && std::env::var_os("TEAM_AGENT_PI_BRIDGE").is_none() {
        let (socket, pane) = caller_identity
            .terminal
            .ok_or("run pair-leader inside a tmux-hosted Pi conversation")?;
        let e = crate::direct_delivery::Endpoint {
            agent: "leader".into(),
            socket,
            pane_id: pane.pane_id.as_str().into(),
            dialect: "pi".into(),
        };
        let deadline = Instant::now() + structured::TIMEOUT;
        let pi = crate::direct_delivery::pi_pane::observe(&e, deadline)?;
        let occupant = pi.caller(&chain)?;
        if occupant["cwd"] != json!(workspace) {
            return Err(UNVERIFIED.into());
        }
        let mut metadata = json!({"paired_pi_pane":true});
        pi.stamp(&mut metadata, occupant);
        pi.verify(&e, deadline)?;
        let result = super::super::super::lease::claim_from_terminal(
            workspace,
            Some(team),
            confirm,
            Some(&metadata),
        )
        .map_err(|e| e.to_string())?;
        if !result.ok {
            return Err(format!("Pi pairing refused: {:?}", result.reason));
        }
        let d = crate::direct_delivery::directory(workspace, Some(team))?;
        let bound = &d.state["leader_receiver"];
        if bound["pi_occupant"] != metadata["pi_occupant"]
            || bound["paired_pi_pane"] != true
            || crate::direct_delivery::pi_pane::observe(&e, deadline)?.caller(&chain)?
                != bound["pi_occupant"]
            || !super::registry::snapshots().iter().any(|entry| {
                entry.workspace == workspace && entry.team_key == team && entry.channel == *bound
            })
        {
            return Err(UNVERIFIED.into());
        }
        println!(
            "{}",
            json!({"ok":true,"status":"paired","team":team,"provider":provider,"owner_epoch":bound["owner_epoch"]})
        );
        return Ok(());
    }
    let mut r = json!({"host":"external","mode":"external_conversation",
        "provider":provider,"workspace":workspace,"leader_session_uuid":structured::nonce()?});
    let mut bind_host = |pid: u32| -> Result<(), String> {
        if !chain[1..].contains(&pid) {
            return Err("native host is not a caller ancestor".into());
        }
        r["host_pid"] = json!(pid);
        r["host_birth"] = json!(crate::lifecycle::carrier::birth_identity(pid)
            .ok_or("native host birth unavailable")?);
        Ok(())
    };
    if provider == "pi" {
        // Pi sets process.title, so argv loses --mode. Use the peer of the
        // very stream on which the authenticated session reply is obtained.
        let socket = PathBuf::from(
            std::env::var_os("TEAM_AGENT_PI_BRIDGE")
                .ok_or("enable the Team Agent Pi bridge extension")?,
        );
        let stamp = bridge_stamp(&socket)?;
        let stream = UnixStream::connect(&socket).map_err(|_| "bridge unavailable")?;
        bind_host(peer(&stream)?)?;
        r["external"] = json!({"socket":socket,"stamp":stamp});
        let reply = bridge_request(&r, stream, "probe", Value::Null)?;
        r["external"]["session"] = reply["session"].clone();
    } else if provider == "codex" {
        let pid = chain
            .iter()
            .copied()
            .skip(1)
            .find(|pid| {
                let Ok(exe) = team_agent_contract::host::process::process_executable_path(*pid)
                else {
                    return false;
                };
                exe.file_stem().is_some_and(|name| name == "codex")
                    && crate::platform::argv::argv_tokens(*pid)
                        .is_some_and(|a| a.iter().any(|v| v == "app-server"))
            })
            .ok_or("run pair-leader inside the native conversation")?;
        bind_host(pid)?;
        let home = PathBuf::from(std::env::var_os("CODEX_HOME").ok_or("CODEX_HOME missing")?)
            .canonicalize()
            .map_err(|_| UNVERIFIED)?;
        let id = std::env::var("CODEX_THREAD_ID").map_err(|_| "CODEX_THREAD_ID missing")?;
        let log = rollout(&home, &id)?;
        let m = fs::symlink_metadata(&log).map_err(|_| UNVERIFIED)?;
        let inspection = remote
            .map(|url| {
                crate::codex_app_server::inspect_endpoint(url, &id).map_err(|e| e.to_string())
            })
            .transpose()?;
        r["external"] = json!({"home":home,"session":id,"rollout":log,"stamp":[m.dev(),m.ino()],"remote":remote,"native_session":inspection.as_ref().map(|i|&i.0.session_id),"remote_proof":inspection.as_ref().map(|i|&i.1)});
        codex(&r, Some(&chain))?;
    } else {
        return Err("pair-leader pi|codex [--team TEAM]".into());
    }
    if process::alive(&r) != Some(true) {
        return Err("native host changed before publication".into());
    }
    let bound = process::publish(workspace, team, &before, r)?;
    if !process::live(workspace, &bound) {
        let reason = probe(&bound)
            .err()
            .unwrap_or_else(|| "owner/receiver registry changed after publication".into());
        process::restore(workspace, team, old, &bound)?;
        return Err(reason);
    }
    println!(
        "{}",
        json!({"ok":true,"status":"paired","provider":provider,"team":team,"owner_epoch":bound["owner_epoch"]})
    );
    Ok(())
}

pub(crate) fn provenance(d: &crate::direct_delivery::Directory) -> Option<Value> {
    let r = &d.state["leader_receiver"];
    process::valid(&d.state,d.team.as_deref()?,r).then(||json!({"v":1,"generation":r["nonce"],"session":r["external"]["session"],"epoch":r["owner_epoch"]}))
}

pub(crate) fn inject(
    d: &crate::direct_delivery::Directory,
    rid: &str,
    id: &str,
    reference: &str,
) -> Result<Value, String> {
    let r = &d.state["leader_receiver"];
    let key = provenance(d).ok_or(UNVERIFIED)?;
    let Some(submit) = crate::station::send::rpc_submission(d, "leader", id, reference, &key)?
    else {
        return Ok(json!({"prior":true}));
    };
    let verify = || {
        let latest = crate::direct_delivery::directory(&d.workspace, d.team.as_deref())?;
        if provenance(&latest) != Some(key.clone())
            || latest.state["leader_receiver"] != *r
            || !process::live(&d.workspace, r)
        {
            return Err(UNVERIFIED.to_string());
        }
        Ok(())
    };
    verify()?;
    let suffix = format!("\n[Team Agent inbox: {reference}]");
    let limit = 65536usize.checked_sub(suffix.len()).ok_or(UNVERIFIED)?;
    let message = format!(
        "{}{suffix}",
        &submit.text[..submit.text.floor_char_boundary(limit)]
    );
    let disposition = if r["provider"] == "pi" {
        submit.begin(rid)?;
        let reply = bridge(
            r,
            "followUp",
            json!({"text":message,"ref":reference,"rid":rid}),
        )?;
        match reply["disposition"].as_str() {
            Some("started") => "started",
            Some("queued") => "queued",
            _ => return Err("uncertain".into()),
        }
    } else {
        let ext = &r["external"];
        let mut command = Command::new("codex");
        command
            .env("CODEX_HOME", path(ext, "home")?)
            .current_dir(&d.workspace)
            .arg("queue")
            .args([
                "--thread",
                ext["session"].as_str().ok_or(UNVERIFIED)?,
                "--message",
                &message,
            ]);
        if let Some(remote) = ext["remote"].as_str() {
            command.args(["--remote", remote]);
        }
        submit.begin(rid)?;
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "uncertain")?;
        let deadline = Instant::now() + structured::TIMEOUT;
        loop {
            if let Some(status) = child.try_wait().map_err(|_| "uncertain")? {
                if !status.success() {
                    return Err("uncertain".into());
                }
                break;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err("uncertain".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        "queued"
    };
    verify()?;
    submit.accept(rid, disposition)?;
    Ok(json!({"disposition":disposition}))
}
