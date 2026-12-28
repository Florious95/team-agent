//! One directly launched, workspace-owned reader per mailbox. The durable
//! position belongs to the local team, not to the lifetime of a leader pane.
use super::{
    client,
    page::{self, Problem},
    store, Request, Return,
};
use crate::{
    platform::{argv::argv_tokens, reaper},
    state::node_owner,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const VERB: &str = "__node-return";

fn root(local: &Path) -> PathBuf {
    local.join(".team/node-returns")
}

fn alive(local: &Path, team: &str) -> bool {
    node_owner::select(local, Some(team)).is_some_and(|s| {
        s.team_key == team
            && !s.state["status"].as_str().is_some_and(crate::state::projection::team_status_is_terminal)
            && !node_owner::is_node(&s.state["team_owner"])
            && !crate::leader::lease::vacant(&s.state)
    })
}

pub(super) struct Leader {
    pub team: String,
    pub holder: String,
}

pub(super) fn leader(local: &Path) -> Option<String> {
    let (source, caller) = crate::cli::send::resolve_caller(local, local, true).ok()?;
    let [binding] = caller.leaders.as_slice() else { return None };
    let team = binding.team.clone();
    if source != local || !alive(local, &team) {
        return None;
    }
    Some(team)
}

pub(super) fn identify(local: &Path, team: String) -> Option<Leader> {
    let path = root(local).join(format!("holder-{}.json", page::digest(&[&team])));
    let _lock = store::lock(local).ok()?;
    let holder: String = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).ok()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(root(local)).ok()?;
            let id = client::nonce();
            store::save(&path, &id).ok()?;
            id
        }
        Err(_) => return None,
    };
    super::valid_holder(&holder).then_some(Leader { team, holder })
}

#[derive(Serialize, Deserialize)]
pub(in crate::cli) struct Route {
    pub team: String,
    pub node: String,
    pub(super) target: String,
    workspace: String,
    remote: String,
    after: String,
    holder: String,
    unknown: bool,
    pid: u32,
    birth: String,
}

impl Route {
    fn key(&self) -> String {
        page::digest(&[&self.team, &self.target, &self.workspace, &self.remote])
    }

    fn path(&self, local: &Path) -> PathBuf {
        root(local).join(format!("{}.json", self.key()))
    }

    fn read(path: &Path) -> Option<Self> {
        let route: Self = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        (path.file_stem()?.to_str()? == route.key()
            && page::position(&route.after)
            && super::valid_holder(&route.holder))
        .then_some(route)
    }

    fn current(&self) -> bool {
        reaper::current_birth(self.pid).as_ref() == Some(&self.birth)
    }

    fn scoped(&self, local: &Path) -> bool {
        self.current()
            && argv_tokens(self.pid).is_some_and(|args| {
                args.get(1..).is_some_and(|args| {
                    args == [
                        VERB,
                        "--workspace",
                        &*local.to_string_lossy(),
                        "--team",
                        &self.team,
                        &self.key(),
                    ]
                })
            })
    }

    fn active_name(&self, local: &Path) -> Option<String> {
        if !alive(local, &self.team) {
            return None;
        }
        store::registered_name(local, &self.target, &self.node)
    }

    fn reap(&self, local: &Path) -> Vec<Value> {
        let mut residuals = Vec::new();
        if !self.current() {
            return residuals;
        }
        if let Some(report) = reaper::verified_tree(
            self.pid,
            local,
            "stop-node-return",
            "return process birth and workspace argv",
            || self.scoped(local),
            |_| true,
            |pid| !crate::platform::process::pid_is_alive(pid),
        ) {
            for pid in report.survivors {
                residuals.push(json!({"kind":"node_return","pid":pid}));
            }
        }
        if self.current() && !residuals.iter().any(|r| r["pid"] == self.pid) {
            residuals.push(json!({"kind":"node_return","pid":self.pid}));
        }
        residuals
    }

    fn fetch(&self, local: &Path, node: &str) -> Result<page::Page, Problem> {
        for limit in [20, 1] {
            let args = [
                "inbox",
                "leader",
                "--workspace",
                &self.workspace,
                "--team",
                &self.remote,
                "--after",
                &self.after,
                "--limit",
                if limit == 20 { "20" } else { "1" },
                "--wait",
                "300",
                "--json",
            ];
            let request = Request {
                node: node.to_owned(),
                argv: args.into_iter().map(str::to_owned).collect(),
                content_len: 0,
                reply: Some(Return { holder: self.holder.clone(), hold: true }),
            };
            match client::fetch(&self.target, &request, &mut || self.active_name(local).is_some()) {
                Ok(output) => return page::Page::parse(output, &self.remote, &self.after, limit),
                Err(client::ReadError::Disconnected) => return Err(Problem::Offline),
                Err(client::ReadError::Oversize) if limit == 20 => continue,
                Err(client::ReadError::Oversize) => return Err(Problem::Invalid),
            }
        }
        Err(Problem::Invalid)
    }

    fn checkpoint(&mut self, path: &Path, position: String) -> std::io::Result<()> {
        self.after = position;
        store::save(path, self)
    }

    fn follow(mut self, local: &Path) -> std::io::Result<()> {
        let path = self.path(local);
        let start = Instant::now();
        let mut first = true;
        let mut retry = 1;
        let mut offline = None;
        let mut prior = None;
        let mut warned = false;
        while let Some(node) = self.active_name(local) {
            let result = self.fetch(local, &node);
            let Some(node) = self.active_name(local) else { break };
            match result {
                Ok(page) => {
                    retry = 1;
                    offline = None;
                    warned = false;
                    self.unknown = false;
                    let mut failed = false;
                    // Readers cannot order opaque cursors. A move back to the
                    // preceding page boundary, however, is provably a replay.
                    if prior
                        .as_ref()
                        .is_some_and(|p| p == &page.cursor || page.messages.iter().any(|m| p == &m.cursor))
                    {
                        page::notify(local,&self.team,&node,"The node returned a repeated position. Check the mailbox with team-agent inbox leader.");
                        break;
                    }
                    if page.cursor != self.after {
                        prior = Some(self.after.clone());
                    }
                    for message in page.messages {
                        let cursor = message.cursor.clone();
                        let id = format!(
                            "node-{}",
                            page::digest(&[&self.target, &self.workspace, &self.remote, &cursor])
                        );
                        // A prior reader can die between the durable append and
                        // the cursor rename. Never ask the station to replay it.
                        let stored = if first { page::stored(local, &self.team, &id) } else { Ok(false) };
                        let Some(node) = self.active_name(local) else { return Ok(()) };
                        if stored.is_err()
                            || (stored == Ok(false) && !message.deliver(local, &self.team, &node, &id))
                        {
                            failed = true;
                            first = true;
                            break;
                        }
                        self.checkpoint(&path, cursor)?;
                        first = false;
                    }
                    if !failed {
                        if self.after != page.cursor {
                            self.checkpoint(&path, page.cursor)?;
                        }
                        if !page.active {
                            break;
                        }
                        continue;
                    }
                }
                Err(Problem::Taken) if self.unknown => {
                    if start.elapsed().as_secs() >= 120 {
                        break;
                    }
                }
                Err(Problem::Offline) => {
                    let since = offline.get_or_insert_with(Instant::now);
                    if !warned && since.elapsed().as_secs() >= 300 {
                        page::notify(local,&self.team,&node,
                            "The node has been unreachable for five minutes. Check the SSH connection. Automatic replies will keep retrying.");
                        warned = true;
                    }
                }
                Err(reason) => {
                    let note = match reason {
                        Problem::Lost => "The saved position no longer exists. Read the node mailbox with team-agent inbox leader and start or claim the team again.",
                        Problem::Taken => "Another leader took over replies. Use team-agent claim-leader with --confirm to take them back.",
                        _ => "The node returned an invalid reply page. Check its team-agent version and read the mailbox with team-agent inbox leader.",
                    };
                    if matches!(reason, Problem::Lost | Problem::Taken) {
                        fs::remove_file(&path)?;
                    }
                    page::notify(local, &self.team, &node, note);
                    break;
                }
            }
            let until = Instant::now() + Duration::from_secs(retry);
            retry = (retry * 2).min(60);
            while Instant::now() < until {
                if self.unknown && start.elapsed().as_secs() >= 120 || self.active_name(local).is_none() {
                    return Ok(());
                }
                thread::sleep(
                    until.saturating_duration_since(Instant::now()).min(Duration::from_millis(500)),
                );
            }
        }
        Ok(())
    }
}

pub(super) fn activate(
    local: &Path,
    leader: &Leader,
    node: &str,
    target: &str,
    scope: &super::Scope,
    unknown: bool,
) -> bool {
    let mut route = Route {
        team: leader.team.clone(),
        node: node.into(),
        target: target.into(),
        workspace: scope.workspace.clone(),
        remote: scope.team.clone(),
        after: scope.after.clone(),
        holder: leader.holder.clone(),
        unknown,
        pid: 0,
        birth: String::new(),
    };
    // Reuse the registry's transaction: removal cannot pass between checking
    // the address and publishing the child. The reader itself does not lock.
    let Ok(_lock) = store::lock(local) else { return false };
    if route.active_name(local).is_none() {
        return false;
    }
    let path = route.path(local);
    if path.exists() {
        let Some(previous) = Route::read(&path) else { return false };
        if previous.current() {
            return previous.scoped(local);
        }
        route.after = previous.after;
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    let mut cmd = Command::new(exe);
    cmd.env_remove("TMUX").env_remove("TMUX_PANE");
    crate::layout::worker_env::scrub_command(&mut cmd);
    cmd.arg(VERB)
        .arg("--workspace")
        .arg(local)
        .arg("--team")
        .arg(&route.team)
        .arg(route.key())
        .current_dir(local)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe. No parent terminal owns the reader.
        unsafe {
            cmd.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
        }
    }
    let Ok(mut child) = cmd.spawn() else { return false };
    route.pid = child.id();
    let started = (|| {
        route.birth = reaper::current_birth(route.pid)?;
        store::save(&path, &route).ok()?;
        child.stdin.take()?.write_all(b"+").ok()?;
        let mut out = child.stdout.take()?;
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let mut ack = [0];
            if out.read_exact(&mut ack).is_ok() {
                let _ = tx.send(ack[0]);
            }
        });
        (rx.recv_timeout(Duration::from_secs(2)).ok()? == b'+').then_some(())
    })();
    if started.is_none() {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    }
    thread::spawn(move || {
        let _ = child.wait();
    });
    true
}

fn routes(local: &Path) -> impl Iterator<Item = Route> {
    fs::read_dir(root(local))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| Route::read(&entry.path()))
}

pub(in crate::cli) fn stop(local: &Path, matches: impl Fn(&Route) -> bool, budget: Duration) -> Vec<Value> {
    let until = Instant::now() + budget;
    let mut residuals = Vec::new();
    for route in routes(local).filter(matches) {
        if Instant::now() < until {
            residuals.extend(route.reap(local));
        } else if route.current() {
            residuals.push(json!({"kind":"node_return","pid":route.pid}));
        }
    }
    residuals
}

pub(super) fn drain(
    local: &Path,
    target: &str,
    workspace: &str,
    team: Option<&str>,
    whole: bool,
) -> Option<super::Scope> {
    let deadline = Instant::now() + Duration::from_secs(if whole { 10 } else { 2 });
    let mut matching = routes(local)
        .filter(|r| {
            r.target == target
                && r.workspace == workspace
                && team.is_none_or(|t| t == r.remote)
                && r.scoped(local)
        })
        .peekable();
    // Never cut off a sibling on an ambiguous, unqualified stop.
    while let Some(route) = matching.next() {
        if team.is_none() && matching.peek().is_some() {
            return None;
        }
        while route.current() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(80));
        }
        if whole && route.current() {
            route.reap(local);
            let saved = Route::read(&route.path(local)).unwrap_or(route);
            return Some(super::Scope { workspace: saved.workspace, team: saved.remote, after: saved.after });
        }
    }
    None
}

pub(crate) fn registered(local: &Path, pid: u32, args: &[String]) -> Option<bool> {
    let [_, verb, ws, path, t, team, key] = args else { return None };
    if verb != VERB || ws != "--workspace" || t != "--team" || Path::new(path) != local {
        return None;
    }
    Some(
        routes(local)
            .any(|r| r.pid == pid && r.team == *team && r.key() == *key && r.current() && alive(local, team)),
    )
}

pub fn run(args: &[String]) -> Result<(), String> {
    let [ws, path, t, team, key] = args else { return Err("invalid reader arguments".into()) };
    let local = Path::new(path);
    if ws != "--workspace" || t != "--team" || key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("invalid reader arguments".into());
    }
    let mut admit = [0];
    std::io::stdin().read_exact(&mut admit).map_err(|e| e.to_string())?;
    let route = Route::read(&root(local).join(format!("{key}.json"))).ok_or("missing reader lease")?;
    if admit != [b'+'] || route.pid != std::process::id() || !route.scoped(local) || route.team != *team {
        return Err("reader lease mismatch".into());
    }
    std::io::stdout().write_all(b"+").and_then(|()| std::io::stdout().flush()).map_err(|e| e.to_string())?;
    route.follow(local).map_err(|e| e.to_string())
}
