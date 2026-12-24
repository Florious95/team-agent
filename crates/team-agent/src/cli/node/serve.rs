use super::{
    accepts, arguments, check_path, option, positional_path, split, store, ExitCode, Request, PROTOCOL,
    VERSION,
};
use crate::state::node_owner;
use std::{
    fs,
    io::{self, BufRead, Read, Write},
    path::{Path, PathBuf},
};

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn expand(path: &str) -> Option<String> {
    check_path(path).ok()?;
    match path.strip_prefix("~/") {
        Some(rest) => Some(format!("{}/{rest}", std::env::var("HOME").ok()?)),
        None => Some(path.into()),
    }
}

fn execute(request: Request, bytes: Vec<u8>, cwd: &Path) -> Option<ExitCode> {
    let (command, args) = request.argv.split_first()?;
    if !accepts(command) || store::check_name(&request.node).is_err() {
        return None;
    }
    let (op, schema, tail) = split(command, args);
    let mut tokens = arguments::parse(schema, tail).ok()?.tokens;
    if option(&tokens, "--node").is_some()
        || command == "claim-leader" && option(&tokens, "--team").is_none()
    {
        return None;
    }
    if let Some(i) = positional_path(command, op, &tokens) {
        tokens[i] = expand(&tokens[i])?;
    }
    let mut temporary = None;
    for token in tokens.iter_mut().take_while(|t| t.as_str() != "--") {
        let (flag, value) = token.split_once('=').unwrap_or((token, ""));
        match flag {
            "--workspace" | "--from" => *token = format!("{flag}={}", expand(value)?),
            "--stdin" | "--file" | "--role-file" => {
                if temporary.is_some() || bytes.is_empty() {
                    return None;
                }
                let path =
                    std::env::temp_dir().join(format!("team-agent-node-{}.md", super::client::nonce()));
                let mut file = store::private_file(&path).ok()?;
                let key = if flag == "--role-file" {
                    "--role-file"
                } else {
                    "--file"
                };
                *token = format!("{key}={}", path.display());
                temporary = Some(Temporary(path));
                file.write_all(&bytes).ok()?;
            }
            _ => (),
        }
    }
    if !bytes.is_empty() && temporary.is_none() {
        return None;
    }
    let mut argv = request.argv[..request.argv.len() - tail.len()].to_vec();
    argv.extend(tokens);
    // This machine entry runs a single request, before launching any workers.
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if matches!(&*name, "TMUX" | "TMUX_PANE") || crate::layout::worker_env::framework_identity(&name) {
            std::env::remove_var(key);
        }
    }
    node_owner::enter(request.node)?;
    Some(crate::cli::run(&argv, cwd))
}

pub(in crate::cli) fn serve(args: &[String], cwd: &Path) -> ExitCode {
    let [token] = args else {
        return ExitCode::Usage;
    };
    if token.len() != 32
        || !token
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return ExitCode::Usage;
    }
    #[cfg(unix)]
    {
        // SAFETY: install the POSIX ignore disposition, not a Rust signal handler.
        // A dropped SSH session must not interrupt an already accepted mutation.
        unsafe {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
        }
    }
    println!("\nteam-agent-node ready {token} {PROTOCOL} {VERSION}");
    let _ = io::stdout().flush();
    let mut input = io::stdin().lock();
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(0) => return ExitCode::Ok, // registration handshake only
        Ok(_) if line.ends_with('\n') => (),
        _ => return ExitCode::Usage,
    }
    let Ok(request) = serde_json::from_str::<Request>(&line) else {
        return ExitCode::Usage;
    };
    let mut bytes = Vec::new();
    if input
        .take(request.content_len as u64)
        .read_to_end(&mut bytes)
        .ok()
        != Some(request.content_len)
    {
        return ExitCode::Usage;
    }
    let code = execute(request, bytes, cwd).unwrap_or_else(|| {
        eprintln!("error: invalid node request; nested --node is not allowed");
        ExitCode::Usage
    });
    let _ = io::stderr().flush();
    println!("\nteam-agent-node end {token} {}", code.code());
    code
}
